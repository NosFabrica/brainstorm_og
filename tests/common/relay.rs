//! A stand-in for the search relay: serves a mutable event set, answers each
//! REQ by matching filters, records every filter it was sent, and opens with an
//! AUTH challenge like the real one.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Default)]
pub struct StubRelay {
    pub url: String,
    pub events: Arc<Mutex<Vec<Value>>>,
    pub filters: Arc<Mutex<Vec<Value>>>,
    /// Connections accepted so far.
    pub connections: Arc<AtomicUsize>,
    /// Filter key -> how many more REQs carrying it get no answer (so the read times out).
    stalls: Arc<Mutex<HashMap<&'static str, u32>>>,
    /// REQs mentioning this key are answered with `CLOSED`.
    refused: Arc<Mutex<Option<&'static str>>>,
    /// REQs for this kind likewise.
    refused_kind: Arc<Mutex<Option<u32>>>,
    /// Reads mentioning this key find nothing, and the "partial" notice is sent
    /// for the first of them on a connection, as the search relay does.
    partial: Arc<Mutex<Option<&'static str>>>,
}

impl StubRelay {
    pub async fn start(events: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = StubRelay {
            url: format!("ws://{}", listener.local_addr().unwrap()),
            events: Arc::new(Mutex::new(events)),
            filters: Arc::default(),
            connections: Arc::default(),
            stalls: Arc::default(),
            refused: Arc::default(),
            refused_kind: Arc::default(),
            partial: Arc::default(),
        };
        let r = relay.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                r.connections.fetch_add(1, Ordering::Relaxed);
                let r = r.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let _ = ws
                        .send(Message::Text(
                            json!(["AUTH", "challenge"]).to_string().into(),
                        ))
                        .await;
                    let mut told = false;
                    while let Some(Ok(frame)) = ws.next().await {
                        // Pings are answered by the library.
                        let Message::Text(req) = frame else {
                            continue;
                        };
                        let Ok(req) = serde_json::from_str::<Value>(&req) else {
                            continue;
                        };
                        if req[0] != "REQ" {
                            continue;
                        }
                        let sub = req[1].clone();
                        let filters: Vec<Value> = req.as_array().unwrap()[2..].to_vec();
                        r.filters.lock().unwrap().extend(filters.clone());
                        if r.stalled(&filters) {
                            continue;
                        }
                        if r.refuses(&filters) {
                            let closed = json!(["CLOSED", sub, "error: refused"]);
                            let _ = ws.send(Message::Text(closed.to_string().into())).await;
                            continue;
                        }
                        let partial = *r.partial.lock().unwrap();
                        if partial.is_some_and(|k| filters.iter().any(|f| f.get(k).is_some())) {
                            let notice = json!(["NOTICE", "partial: some"]);
                            let said = std::mem::replace(&mut told, true);
                            for m in (!said)
                                .then_some(notice)
                                .into_iter()
                                .chain([json!(["EOSE", sub])])
                            {
                                let _ = ws.send(Message::Text(m.to_string().into())).await;
                            }
                            continue;
                        }
                        let mut hits: Vec<Value> = r
                            .events
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|e| filters.iter().any(|f| matches(f, e)))
                            .cloned()
                            .collect();
                        // Newest first, as relays answer a `limit`.
                        hits.sort_by_key(|e| std::cmp::Reverse(e["created_at"].as_u64()));
                        if let Some(l) = filters.iter().map(|f| f["limit"].as_u64()).max().flatten()
                        {
                            hits.truncate(l as usize);
                        }
                        for e in hits {
                            let _ = ws
                                .send(Message::Text(json!(["EVENT", sub, e]).to_string().into()))
                                .await;
                        }
                        let _ = ws
                            .send(Message::Text(json!(["EOSE", sub]).to_string().into()))
                            .await;
                    }
                });
            }
        });
        relay
    }

    /// Leave the next `times` REQs mentioning `key` unanswered.
    pub fn stall(&self, key: &'static str, times: u32) {
        self.stalls.lock().unwrap().insert(key, times);
    }

    /// Hold back what reads mentioning `key` would find; `None` stops.
    pub fn set_partial(&self, key: Option<&'static str>) {
        *self.partial.lock().unwrap() = key;
    }

    /// Refuse REQs mentioning `key`; `None` stops refusing.
    pub fn refuse(&self, key: Option<&'static str>) {
        *self.refused.lock().unwrap() = key;
    }

    fn refuses(&self, filters: &[Value]) -> bool {
        let key = *self.refused.lock().unwrap();
        let kind = *self.refused_kind.lock().unwrap();
        key.is_some_and(|k| filters.iter().any(|f| f.get(k).is_some()))
            || kind.is_some_and(|k| filters.iter().any(|f| f["kinds"] == json!([k])))
    }

    /// Refuse REQs for `kind`; `None` stops refusing.
    pub fn refuse_kind(&self, kind: Option<u32>) {
        *self.refused_kind.lock().unwrap() = kind;
    }

    fn stalled(&self, filters: &[Value]) -> bool {
        let mut stalls = self.stalls.lock().unwrap();
        for (key, left) in stalls.iter_mut() {
            if *left > 0 && filters.iter().any(|f| f.get(*key).is_some()) {
                *left -= 1;
                return true;
            }
        }
        false
    }

    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    pub fn push(&self, event: Value) {
        self.events.lock().unwrap().push(event);
    }

    /// Filters sent so far that mention `key` (e.g. `"ids"`, `"#e"`).
    pub fn filters_with(&self, key: &str) -> Vec<Value> {
        self.filters
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.get(key).is_some())
            .cloned()
            .collect()
    }
}

fn matches(f: &Value, e: &Value) -> bool {
    let within = |key: &str, val: &Value| match f.get(key).and_then(Value::as_array) {
        Some(list) => list.contains(val),
        None => true,
    };
    if !within("ids", &e["id"]) || !within("authors", &e["pubkey"]) || !within("kinds", &e["kind"])
    {
        return false;
    }
    for (key, want) in f.as_object().unwrap() {
        let Some(name) = key.strip_prefix('#') else {
            continue;
        };
        let want = want.as_array().unwrap();
        let has = e["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t[0] == name && t.get(1).is_some_and(|v| want.contains(v)));
        if !has {
            return false;
        }
    }
    true
}

pub fn event(id: &str, pubkey: &str, kind: u32, content: &str, tags: Value) -> Value {
    json!({
        "id": id, "pubkey": pubkey, "kind": kind, "created_at": 1_700_000_000,
        "tags": tags, "content": content, "sig": "0".repeat(128),
    })
}
