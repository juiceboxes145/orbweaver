//! One JavaScript isolate, driven in lock-step "turns".
//!
//! The simulator hands the isolate exactly one event, waits for it to go quiet
//! (all microtasks drained), and collects what it did as a list of effects.
//! Only one turn is ever in flight per simulation, which is what makes async
//! JavaScript reproducible: nothing can resolve except through the event queue.
//!
//! All isolates of a simulation live on the simulation's own thread. Handing
//! each turn to another thread would cost far more than running it.

use deno_core::{JsRuntime, JsRuntimeForSnapshot, OpState, PollEventLoopOptions, RuntimeOptions, extension, op2, v8};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Once, OnceLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Real time a single turn may take before the program is considered hung.
const HANG_LIMIT_MS: u64 = 3000;

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Send { to: String, src_port: u16, port: u16, ttl: u8, data: Vec<u8> },
    Timer { id: u64, delay_us: u64 },
    /// log, publish, store, assert, violation, verdict or crash, plus its text.
    Out { kind: String, text: String },
}

#[derive(Default)]
struct Mailbox {
    event: String,
    body: Vec<u8>,
    effects: Vec<Effect>,
}

#[op2]
#[string]
fn op_orb_event(state: &mut OpState) -> String {
    std::mem::take(&mut state.borrow_mut::<Mailbox>().event)
}

#[op2]
#[buffer]
fn op_orb_body(state: &mut OpState) -> Vec<u8> {
    std::mem::take(&mut state.borrow_mut::<Mailbox>().body)
}

#[op2(fast)]
fn op_orb_out(state: &mut OpState, #[string] kind: String, #[string] text: String) {
    state.borrow_mut::<Mailbox>().effects.push(Effect::Out { kind, text });
}

#[op2(fast)]
fn op_orb_send(
    state: &mut OpState,
    #[string] to: String,
    src_port: u32,
    port: u32,
    ttl: u32,
    #[buffer] data: &[u8],
) {
    state.borrow_mut::<Mailbox>().effects.push(Effect::Send {
        to,
        src_port: src_port as u16,
        port: port as u16,
        ttl: ttl.min(255) as u8,
        data: data.to_vec(),
    });
}

#[op2(fast)]
fn op_orb_timer(state: &mut OpState, id: f64, delay_us: f64) {
    state
        .borrow_mut::<Mailbox>()
        .effects
        .push(Effect::Timer { id: id as u64, delay_us: delay_us as u64 });
}

extension!(orb, ops = [op_orb_event, op_orb_body, op_orb_out, op_orb_send, op_orb_timer]);

pub struct Vm {
    /// Always Some, until drop.
    rt: Option<JsRuntime>,
    dog: WatchdogEntry,
}

/// Terminates turns that never yield. One thread watches every isolate.
struct Watched {
    handle: v8::IsolateHandle,
    /// Milliseconds since `clock()` when the current turn began, or IDLE.
    since: AtomicU64,
    fired: AtomicBool,
}
type WatchdogEntry = Arc<Watched>;
const IDLE: u64 = u64::MAX;

fn clock() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn watch(handle: v8::IsolateHandle) -> WatchdogEntry {
    static ALL: OnceLock<Mutex<Vec<Weak<Watched>>>> = OnceLock::new();
    let entry = Arc::new(Watched { handle, since: AtomicU64::new(IDLE), fired: AtomicBool::new(false) });
    let all = ALL.get_or_init(|| {
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let now = clock();
                ALL.get().unwrap().lock().unwrap().retain(|w| {
                    let Some(w) = w.upgrade() else { return false };
                    let since = w.since.load(SeqCst);
                    if since != IDLE && now.saturating_sub(since) > HANG_LIMIT_MS {
                        w.fired.store(true, SeqCst);
                        w.handle.terminate_execution();
                    }
                    true
                });
            }
        });
        Mutex::new(vec![])
    });
    all.lock().unwrap().push(Arc::downgrade(&entry));
    entry
}

pub enum Program<'a> {
    /// A node: top-level await is allowed and the script may run forever.
    Node(&'a str),
    /// A script that defines a function the host calls once per turn.
    Function { source: &'a str, name: &'a str },
}

/// V8 must be initialised once, from a thread that outlives the isolates.
pub fn init_v8() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| JsRuntime::init_platform(None));
}

/// V8 schedules its own housekeeping (garbage collection) through Tokio. One
/// small runtime serves every isolate; programs never touch it.
fn housekeeping() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("could not start Tokio")
    })
}

/// An image of a fresh isolate, taken once at startup. Starting nodes from it
/// skips loading Deno's core scripts, which matters because hunts boot
/// thousands of them.
fn snapshot() -> &'static [u8] {
    static IMAGE: OnceLock<&'static [u8]> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let make = || {
            let _tokio = housekeeping().enter();
            let options = RuntimeOptions { extensions: vec![orb::init()], ..Default::default() };
            &*Box::leak(JsRuntimeForSnapshot::new(options).snapshot())
        };
        // Its own thread, so that no other isolate is entered around it.
        std::thread::spawn(make).join().expect("could not take a V8 snapshot")
    })
}

impl Vm {
    pub fn spawn() -> Vm {
        init_v8();
        let startup_snapshot = Some(snapshot());
        let _tokio = housekeeping().enter();
        let mut rt =
            JsRuntime::new(RuntimeOptions { extensions: vec![orb::init()], startup_snapshot, ..Default::default() });
        rt.op_state().borrow_mut().put(Mailbox::default());
        rt.execute_script("orbweaver:prelude", include_str!("prelude.js")).expect("prelude must load");
        let dog = watch(rt.v8_isolate().thread_safe_handle());
        // SAFETY: a new isolate starts out entered. Between turns every isolate
        // is exited, so any number can take turns on this thread, in any order.
        unsafe { rt.v8_isolate().exit() };
        Vm { rt: Some(rt), dog }
    }

    /// Loads user code after handling `event`.
    pub fn boot(&mut self, event: Value, program: Program) -> Vec<Effect> {
        // Everything is kept on line 1 so that error positions match the source.
        let script = match program {
            Program::Node(src) => format!("(async()=>{{{src}\n}})().catch(__crash)"),
            Program::Function { source, name } => format!(
                "{source}\n;if(typeof {name}!=='function')throw new Error('expected a function called {name}');globalThis.__user={name};"
            ),
        };
        self.run(event, vec![], Some(script))
    }

    pub fn turn(&mut self, event: Value, body: Vec<u8>) -> Vec<Effect> {
        self.run(event, body, None)
    }

    fn run(&mut self, event: Value, body: Vec<u8>, script: Option<String>) -> Vec<Effect> {
        let _tokio = housekeeping().enter();
        let rt = self.rt.as_mut().unwrap();
        let state = rt.op_state();
        {
            let mut state = state.borrow_mut();
            let mb = state.borrow_mut::<Mailbox>();
            mb.event = event.to_string();
            mb.body = body;
        }
        self.dog.since.store(clock(), SeqCst);
        // SAFETY: paired with the exit below; nothing in between can return early.
        unsafe { rt.v8_isolate().enter() };
        let mut error = rt.execute_script("orbweaver:turn", "__turn()").err().map(|e| e.to_string());
        if let (None, Some(script)) = (&error, script) {
            error = rt.execute_script("program.js", script).err().map(|e| e.to_string());
        }
        // Drains microtasks and surfaces unhandled rejections.
        let mut cx = Context::from_waker(Waker::noop());
        if let Poll::Ready(Err(e)) = rt.poll_event_loop(&mut cx, PollEventLoopOptions::default()) {
            error.get_or_insert(e.to_string());
        }
        // SAFETY: entered above.
        unsafe { rt.v8_isolate().exit() };
        self.dog.since.store(IDLE, SeqCst);

        let mut effects = std::mem::take(&mut state.borrow_mut().borrow_mut::<Mailbox>().effects);
        if self.dog.fired.load(SeqCst) {
            // How far a runaway turn got depends on the machine, so discard it all.
            effects.clear();
            error = Some("Stopped: this program ran for 3 seconds without yielding (infinite loop?)".into());
        }
        if let Some(text) = error {
            effects.push(Effect::Out { kind: "crash".into(), text });
        }
        effects
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let _tokio = housekeeping().enter();
        if let Some(mut rt) = self.rt.take() {
            // SAFETY: dropping an isolate exits it, so it has to be entered.
            unsafe { rt.v8_isolate().enter() };
            drop(rt);
        }
    }
}

/// The boot event for isolates that aren't nodes (interceptors, checkers).
pub fn helper_boot(seed: u64) -> Value {
    json!({ "k": "none", "now": 0, "seed": [seed as u32, (seed >> 32) as u32] })
}
