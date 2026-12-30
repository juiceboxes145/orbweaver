use anyhow::{Context, Result, bail};
use orbweaver::hunt::{Progress, Repro, hunt};
use orbweaver::scenario::Scenario;
use orbweaver::sim::Sim;
use std::path::PathBuf;
use std::time::Instant;

const HELP: &str = "\
Orbweaver: a deterministic network lab

  orbweaver serve [--port 7788]                     open the lab in a browser
  orbweaver run <scenario> [--seed 1] [--ms 10000]  run once, print the log
  orbweaver hunt <scenario> [--trials 500] [--seed 1] [--out repro.json]
                                                    search for a bug; exits 1 if found
  orbweaver replay <repro.json> [--latest]          re-run a found bug; exits 1 if it still
                                                    fails (--latest uses the code on disk)

  --scenarios <folder>  where scenarios live (default: ./scenarios)";

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        let found = self.0.iter().position(|a| a == name);
        found.map(|i| self.0.remove(i)).is_some()
    }
    fn option(&mut self, name: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|a| a == name) else { return Ok(None) };
        self.0.remove(i);
        if i >= self.0.len() {
            bail!("{name} needs a value");
        }
        Ok(Some(self.0.remove(i)))
    }
    fn number(&mut self, name: &str, default: u64) -> Result<u64> {
        self.option(name)?.map_or(Ok(default), |v| v.parse().with_context(|| format!("{name} must be a whole number")))
    }
    fn next(&mut self, what: &str) -> Result<String> {
        if self.0.is_empty() {
            bail!("missing {what}\n\n{HELP}");
        }
        Ok(self.0.remove(0))
    }
    fn done(&self) -> Result<()> {
        if let Some(extra) = self.0.first() {
            bail!("unexpected argument \"{extra}\"\n\n{HELP}");
        }
        Ok(())
    }
}

fn scenario_root(args: &mut Args) -> Result<PathBuf> {
    if let Some(p) = args.option("--scenarios")? {
        return Ok(p.into());
    }
    let local = PathBuf::from("scenarios");
    Ok(if local.is_dir() { local } else { PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenarios") })
}

fn print_log(sim: &Sim) {
    for l in &sim.logs {
        println!("{:>10.3} ms  {:<10} {}", l.t as f64 / 1000.0, l.node, l.text);
    }
}

fn main() -> Result<()> {
    orbweaver::vm::init_v8();
    let mut args = Args(std::env::args().skip(1).collect());
    let root = scenario_root(&mut args)?;
    let command = if args.0.is_empty() { "serve".into() } else { args.0.remove(0) };
    match command.as_str() {
        "serve" => {
            let port = args.number("--port", 7788)?;
            args.done()?;
            let port = u16::try_from(port).context("--port must be below 65536")?;
            orbweaver::server::serve(root, port)
        }
        "run" => {
            let (seed, ms) = (args.number("--seed", 1)?, args.number("--ms", 10_000)?);
            let name = args.next("scenario name")?;
            args.done()?;
            let started = Instant::now();
            let mut sim = Sim::new(Scenario::load(&root, &name)?, seed, vec![], true)?;
            sim.run_until(ms * 1000, None, false);
            print_log(&sim);
            println!(
                "\n{} events, {} packets, {ms} simulated ms in {:.0?}. Fingerprint {:016x}",
                sim.steps, sim.sent.len(), started.elapsed(), sim.hash
            );
            for v in &sim.violations {
                println!("BROKEN at {:.3} ms: {}", v.t as f64 / 1000.0, v.text);
            }
            std::process::exit(!sim.violations.is_empty() as i32)
        }
        "hunt" => {
            let (seed, trials) = (args.number("--seed", 1)?, args.number("--trials", 500)?);
            let out = args.option("--out")?;
            let name = args.next("scenario name")?;
            args.done()?;
            let progress = Progress::default();
            let started = Instant::now();
            let found = hunt(&Scenario::load(&root, &name)?, seed, trials, &progress)?;
            use std::sync::atomic::Ordering::SeqCst;
            println!(
                "{} simulations, {} events, {:.0} simulated seconds in {:.1?}",
                progress.trials.load(SeqCst), progress.events.load(SeqCst),
                progress.simulated_us.load(SeqCst) as f64 / 1e6, started.elapsed()
            );
            let Some(f) = found else {
                println!("No bug found.");
                return Ok(());
            };
            println!("\nFOUND in trial {}: {}", f.trial, f.repro.violation.text);
            println!("Shrunk from {} faults to these steps (seed {}):", f.faults_before, f.repro.seed);
            for e in &f.repro.faults {
                println!("  {:>10.3} ms  {}", e.at_us as f64 / 1000.0, serde_json::to_string(&e.mutation)?);
            }
            println!("  {:>10.3} ms  {}", f.repro.violation.t as f64 / 1000.0, f.repro.violation.text);
            if let Some(out) = out {
                std::fs::write(&out, serde_json::to_string_pretty(&f.repro)?)?;
                println!("Saved to {out}");
            }
            std::process::exit(1)
        }
        "replay" => {
            let latest = args.flag("--latest");
            let path = args.next("reproduction file")?;
            args.done()?;
            let text = std::fs::read_to_string(&path).with_context(|| format!("could not read {path}"))?;
            let mut repro: Repro = serde_json::from_str(&text).context("not a reproduction file")?;
            if latest {
                repro.scenario = Scenario::load(&root, &repro.scenario.name)?;
            }
            let mut sim = repro.sim(true)?;
            sim.run_until(repro.scenario.horizon_ms * 1000, None, true);
            print_log(&sim);
            match sim.violations.first() {
                Some(v) => {
                    println!("\nStill fails at {:.3} ms: {}", v.t as f64 / 1000.0, v.text);
                    let same = format!("{:016x}", sim.hash) == repro.hash;
                    println!("History is {} the recorded one.", if same { "identical to" } else { "different from" });
                    std::process::exit(1)
                }
                None => println!("\nNo longer fails."),
            }
            Ok(())
        }
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            Ok(())
        }
        other => bail!("unknown command \"{other}\"\n\n{HELP}"),
    }
}
