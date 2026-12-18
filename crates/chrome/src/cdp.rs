//! Minimal async Chrome DevTools Protocol client. One WebSocket multiplexes
//! many commands: each gets an auto-incrementing `id`; the reader matches
//! `{id,result}`/`{id,error}` responses back to the waiting caller. Event
//! messages (no `id`) are ignored, except `Inspector.targetCrashed`, which is
//! remembered: [`CdpClient::crashed`].

use agent_controller_core::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>>;

pub struct CdpClient {
    next_id: AtomicU64,
    cmd_tx: mpsc::UnboundedSender<Message>,
    pending: Pending,
    crashed: Arc<AtomicBool>,
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Arc<Self>> {
        let (ws, _) = connect_async(url)
            .await
            .map_err(|e| anyhow!("connecting to CDP endpoint {url}: {e}"))?;
        let (mut write, mut read) = ws.split();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Message>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(msg) = cmd_rx.recv().await {
                if write.send(msg).await.is_err() {
                    break;
                }
            }
        });

        let pending_r = pending.clone();
        let crashed = Arc::new(AtomicBool::new(false));
        let crashed_r = crashed.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = read.next().await {
                if let Message::Text(txt) = msg {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        if v.get("method").and_then(Value::as_str)
                            == Some("Inspector.targetCrashed")
                        {
                            crashed_r.store(true, Ordering::SeqCst);
                        }
                        if let Some(id) = v.get("id").and_then(Value::as_u64) {
                            if let Some(tx) = pending_r.lock().await.remove(&id) {
                                if let Some(err) = v.get("error") {
                                    let msg = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("CDP error");
                                    let _ = tx.send(Err(msg.to_string()));
                                } else {
                                    let _ = tx
                                        .send(Ok(v.get("result").cloned().unwrap_or(Value::Null)));
                                }
                            }
                        }
                    }
                }
            }
            let mut p = pending_r.lock().await;
            for (_, tx) in p.drain() {
                let _ = tx.send(Err("CDP connection closed".into()));
            }
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            cmd_tx,
            pending,
            crashed,
        }))
    }

    /// Whether the page's renderer has crashed: Chrome sent
    /// `Inspector.targetCrashed` on this connection. A connection made after the
    /// crash gets it as soon as it sends `Inspector.enable` (measured on
    /// chrome-headless-shell 156 and Chrome headless=new); a busy page does not.
    pub fn crashed(&self) -> bool {
        self.crashed.load(Ordering::SeqCst)
    }

    /// Send a CDP command and await its result, or fail after `wait`.
    pub async fn send_within(
        &self,
        method: &str,
        params: Value,
        wait: std::time::Duration,
    ) -> std::result::Result<Value, String> {
        tokio::time::timeout(wait, self.send(method, params))
            .await
            .map_err(|_| format!("{method}: no answer in {}s", wait.as_secs()))?
    }

    /// Send a CDP command and await its result.
    pub async fn send(&self, method: &str, params: Value) -> std::result::Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let envelope = json!({ "id": id, "method": method, "params": params });
        self.cmd_tx
            .send(Message::Text(envelope.to_string().into()))
            .map_err(|_| "CDP writer is gone".to_string())?;
        rx.await.map_err(|_| "CDP response dropped".to_string())?
    }
}

#[cfg(test)]
mod tests {
    //! Against a fake CDP endpoint: a websocket that answers every command and,
    //! when told to, sends `Inspector.targetCrashed` first, as a crashed page
    //! does on `Inspector.enable` (measured, crash.rs). No Chrome runs.
    use super::*;
    use tokio::net::TcpListener;

    async fn fake(crashed: bool, answer: bool) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            let (sock, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                if crashed {
                    let ev = json!({ "method": "Inspector.targetCrashed", "params": {} });
                    ws.send(Message::Text(ev.to_string().into())).await.unwrap();
                }
                if answer {
                    let r = json!({ "id": v["id"], "result": {} });
                    ws.send(Message::Text(r.to_string().into())).await.unwrap();
                }
            }
        });
        url
    }

    #[tokio::test]
    async fn a_crashed_page_is_known_by_the_reply_to_inspector_enable() {
        let c = CdpClient::connect(&fake(true, true).await).await.unwrap();
        let wait = std::time::Duration::from_secs(2);
        c.send_within("Inspector.enable", json!({}), wait)
            .await
            .unwrap();
        assert!(c.crashed());
    }

    #[tokio::test]
    async fn a_live_page_is_not_crashed_and_a_silent_one_times_out() {
        let c = CdpClient::connect(&fake(false, true).await).await.unwrap();
        let wait = std::time::Duration::from_secs(2);
        c.send_within("Inspector.enable", json!({}), wait)
            .await
            .unwrap();
        assert!(!c.crashed());
        let quiet = CdpClient::connect(&fake(false, false).await).await.unwrap();
        let short = std::time::Duration::from_millis(200);
        let e = quiet
            .send_within("Runtime.evaluate", json!({}), short)
            .await
            .unwrap_err();
        assert!(e.contains("no answer"), "{e}");
    }
}
