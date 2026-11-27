//! Last-resort lookup in Primal's caching service.
//!
//! Lists made in Primal often reference notes that only Primal's cache has
//! (no public relay returns them). Primal's cache speaks its own request
//! format over a websocket: `["REQ", id, {"cache": ["events", {"event_ids": [...]}]}]`.
//! Every returned event's id and signature are verified before use, so the
//! cache can't inject forged content; it only learns which ids we asked for.
//!
//! One connection is kept open (opened at launch by [`warm_up`]) and reused,
//! so a lookup costs a single round trip; it reconnects if it has dropped.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use nostr_sdk::prelude::*;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const PRIMAL_CACHE: &str = "wss://cache2.primal.net/v1";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

static CONNECTION: tokio::sync::Mutex<Option<Socket>> = tokio::sync::Mutex::const_new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

async fn connect() -> Option<Socket> {
    tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(PRIMAL_CACHE))
        .await
        .ok()?
        .ok()
        .map(|(ws, _)| ws)
}

/// Opens the shared connection ahead of time (no-op if already open).
pub async fn warm_up() {
    let mut conn = CONNECTION.lock().await;
    if conn.is_none() {
        *conn = connect().await;
    }
}

/// Fetches events by id from Primal's cache. Returns only events that were
/// asked for and whose id and signature verify.
pub async fn events_by_id(ids: &[EventId], timeout: Duration) -> Vec<Event> {
    if ids.is_empty() {
        return Vec::new();
    }
    let mut conn = CONNECTION.lock().await;
    // Use the open connection; on failure, reconnect once and retry.
    for attempt in 0..2 {
        if conn.is_none() {
            *conn = connect().await;
        }
        let Some(ws) = conn.as_mut() else { return Vec::new() };
        match tokio::time::timeout(timeout, query(ws, ids)).await {
            Ok(Some(events)) => return events,
            _ => {
                *conn = None; // broken or timed out: drop it
                if attempt == 1 {
                    return Vec::new();
                }
            }
        }
    }
    Vec::new()
}

async fn query(ws: &mut Socket, ids: &[EventId]) -> Option<Vec<Event>> {
    let sub = format!("boris-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let hex: Vec<String> = ids.iter().map(|i| i.to_hex()).collect();
    let req = serde_json::json!(["REQ", sub, { "cache": ["events", { "event_ids": hex }] }]);
    ws.send(Message::Text(req.to_string().into())).await.ok()?;
    let wanted: std::collections::HashSet<EventId> = ids.iter().copied().collect();
    let mut out = Vec::new();
    loop {
        let msg = ws.next().await?.ok()?;
        let text = match msg {
            Message::Text(t) => t,
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
                continue;
            }
            Message::Close(_) => return None,
            _ => continue,
        };
        let Ok(serde_json::Value::Array(parts)) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        // Ignore anything belonging to other (earlier, timed-out) requests.
        if parts.get(1).and_then(|v| v.as_str()) != Some(sub.as_str()) {
            continue;
        }
        match parts.first().and_then(|v| v.as_str()) {
            Some("EVENT") => {
                let Some(ev) = parts.get(2).and_then(|v| serde_json::from_value::<Event>(v.clone()).ok()) else { continue };
                if wanted.contains(&ev.id) && ev.verify().is_ok() {
                    out.push(ev);
                }
            }
            Some("EOSE") => {
                let close = serde_json::json!(["CLOSE", sub]);
                let _ = ws.send(Message::Text(close.to_string().into())).await;
                return Some(out);
            }
            Some("NOTICE") | Some("CLOSED") => return Some(out),
            _ => {}
        }
    }
}
