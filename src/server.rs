//! Serves the page and its WebSocket, to this computer only.

use crate::lab::{self, Cmd};
use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::get};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use tokio::sync::{broadcast, oneshot};

#[derive(Clone)]
struct App {
    tx: Sender<Cmd>,
    out: broadcast::Sender<Arc<str>>,
}

pub fn serve(root: PathBuf, port: u16) -> Result<()> {
    let (tx, rx) = channel();
    let (out, _) = broadcast::channel(128);
    let app = App { tx: tx.clone(), out: out.clone() };
    std::thread::spawn(move || {
        if let Err(e) = lab::run(root, rx, tx, out) {
            eprintln!("Orbweaver stopped: {e:#}");
            std::process::exit(1);
        }
    });
    tokio::runtime::Runtime::new()?.block_on(async move {
        let page = |body: &'static str, kind: &'static str| {
            get(move || async move { ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], body) })
        };
        let router = Router::new()
            .route("/", page(include_str!("../ui/index.html"), "text/html; charset=utf-8"))
            .route("/app.js", page(include_str!("../ui/app.js"), "text/javascript; charset=utf-8"))
            .route("/style.css", page(include_str!("../ui/style.css"), "text/css; charset=utf-8"))
            .route("/ws", get(upgrade))
            .route("/capture.pcap", get(capture))
            .route("/repro.json", get(repro))
            .layer(from_fn(local_only))
            .with_state(app);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("could not use port {port}; try --port with another number"))?;
        println!("Orbweaver is running at http://localhost:{}", listener.local_addr()?.port());
        axum::serve(listener, router).await?;
        Ok(())
    })
}

/// Other websites open in the same browser must not be able to drive the lab,
/// whether directly or by pointing their own domain at 127.0.0.1.
async fn local_only(req: Request, next: Next) -> Response {
    if !is_local(req.headers()) {
        return (StatusCode::FORBIDDEN, "Orbweaver only answers its own page.").into_response();
    }
    next.run(req).await
}

fn is_local(headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).map(|v| v.to_str().unwrap_or("invalid"));
    let authority = header(header::HOST).unwrap_or("");
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    let same_origin = header(header::ORIGIN).is_none_or(|o| o == format!("http://{authority}"));
    (host == "localhost" || host == "127.0.0.1") && same_origin
}

async fn capture(State(app): State<App>) -> Response {
    let (tx, rx) = oneshot::channel();
    let _ = app.tx.send(Cmd::Capture(tx));
    match rx.await {
        Ok(bytes) => download("orbweaver.pcap", "application/vnd.tcpdump.pcap", bytes),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn repro(State(app): State<App>) -> Response {
    let (tx, rx) = oneshot::channel();
    let _ = app.tx.send(Cmd::Repro(tx));
    match rx.await {
        Ok(Some(text)) => download("orbweaver-repro.json", "application/json", text.into_bytes()),
        _ => (StatusCode::NOT_FOUND, "Nothing has broken in this simulation yet.").into_response(),
    }
}

fn download(name: &str, kind: &'static str, body: Vec<u8>) -> Response {
    let disposition = format!("attachment; filename=\"{name}\"");
    ([(header::CONTENT_TYPE, kind.to_string()), (header::CONTENT_DISPOSITION, disposition)], body).into_response()
}

async fn upgrade(State(app): State<App>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| talk(app, socket))
}

async fn talk(app: App, mut socket: WebSocket) {
    let mut updates = app.out.subscribe();
    let _ = app.tx.send(Cmd::Refresh);
    loop {
        tokio::select! {
            update = updates.recv() => match update {
                Ok(text) => {
                    if socket.send(Message::Text(text.as_ref().into())).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    updates = updates.resubscribe();
                    let _ = app.tx.send(Cmd::Refresh);
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(request) => { let _ = app.tx.send(Cmd::Browser(request)); }
                    Err(e) => {
                        let error = json!({ "type": "error", "text": format!("That request made no sense: {e}") });
                        let _ = socket.send(Message::Text(error.to_string().into())).await;
                    }
                },
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            },
        }
    }
}
