//! Reads from the search relay, over one shared connection.
//!
//! One relay, from config — deliberately not a fan-out. The original design
//! raced six public relays behind `nprofile` hints, which is what produced a
//! ~12s worst case on a cache miss and dialled attacker-supplied addresses.
//! Everything comes from the shared search relay (`wss://search.brainstorm.world`),
//! which carries no SSRF surface because the URL is ours, not the pointer's.
//! It refuses a read naming no lens, so every filter carries `include:spam`:
//! plain recall, no ranking, nothing filtered.
//!
//! Dialling cost about three times what the read itself did (~290 ms against
//! ~100 ms), so the socket is kept and each read is a subscription on it. One
//! task owns the socket; [`RelayClient::read`] hands it filters and waits. The
//! task dials on the first read and redials when a read finds the socket gone.
//!
//! Relays cap subscriptions per connection, so when that one is full, and only
//! then, reads spill onto further ones, which close again once idle. Without
//! them a slow relay turns the cap into a queue most reads time out in.

use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval_at, sleep_until, timeout, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Times a read is put on a socket before a drop fails it: once, and once more
/// if the connection under it goes away.
const MAX_SENDS: u8 = 2;

#[derive(Clone, Debug)]
pub struct RelayOptions {
    /// Whole budget of one read: queueing, dialling and any resend included.
    pub read_timeout: Duration,
    /// Open subscriptions per connection. Relays refuse REQs over their own
    /// `max_subscriptions` (NIP-11), so stay under it.
    pub max_subscriptions: usize,
    /// Connections when every subscription is taken; reads past that queue.
    pub max_connections: usize,
    /// Keeps an idle socket open through the proxies in between.
    pub ping_every: Duration,
    /// Silence after a ping that means the socket is dead. Well under
    /// `read_timeout`, so a read that lands on a dead one still has time to redial.
    pub pong_wait: Duration,
}

impl RelayOptions {
    pub fn new(read_timeout: Duration, max_subscriptions: usize, max_connections: usize) -> Self {
        RelayOptions {
            read_timeout,
            max_subscriptions,
            max_connections,
            ping_every: Duration::from_secs(25),
            pong_wait: read_timeout / 2,
        }
    }
}

/// Handle to the shared connections. Clones share them.
#[derive(Clone)]
pub struct RelayClient {
    inner: Arc<Inner>,
}

struct Inner {
    url: String,
    options: RelayOptions,
    /// Filled from the front, so the later ones are used only under load.
    lanes: Mutex<Vec<Lane>>,
    next_id: AtomicU64,
    /// One per subscription of every lane: a permit means some lane has room.
    slots: Arc<Semaphore>,
    stats: Arc<Stats>,
}

/// One connection's place, whether or not it is open.
struct Lane {
    /// The connection task's inbox. Spawned on the first read, so building the
    /// client needs no runtime, and again should the task ever die.
    task: Option<mpsc::UnboundedSender<Command>>,
    slots: Arc<Semaphore>,
}

/// Held by a read until its subscription is closed. The lane's is declared
/// first, so it drops first and `any` never promises room that isn't there yet.
struct Slot {
    _lane: OwnedSemaphorePermit,
    _any: OwnedSemaphorePermit,
}

#[derive(Default)]
struct Stats {
    connected: AtomicUsize,
    connections: AtomicU64,
}

enum Command {
    Read(u64, Subscription),
    /// The reader is gone: close its subscription, if it is still open.
    Cancel(u64),
}

struct Subscription {
    filters: Vec<Value>,
    /// Ends the read early, when a `limit` is the whole question.
    limit: Option<u64>,
    events: Vec<Value>,
    sends: u8,
    reply: oneshot::Sender<Result<Vec<Value>>>,
    _slot: Slot,
}

/// Frees the subscription of a read that timed out or was dropped.
struct CancelOnDrop {
    task: mpsc::UnboundedSender<Command>,
    id: u64,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self.task.send(Command::Cancel(self.id));
    }
}

impl RelayClient {
    pub fn new(url: impl Into<String>, options: RelayOptions) -> Self {
        RelayClient {
            inner: Arc::new(Inner {
                url: url.into(),
                slots: Arc::new(Semaphore::new(
                    options.max_subscriptions * options.max_connections,
                )),
                lanes: Mutex::new(
                    (0..options.max_connections)
                        .map(|_| Lane {
                            task: None,
                            slots: Arc::new(Semaphore::new(options.max_subscriptions)),
                        })
                        .collect(),
                ),
                options,
                next_id: AtomicU64::new(1),
                stats: Arc::default(),
            }),
        }
    }

    pub fn url(&self) -> &str {
        &self.inner.url
    }

    /// Every event matching any of `filters`, in one REQ, up to EOSE. The
    /// `include:spam` lens is added here so no read can forget it.
    ///
    /// `Ok` means the relay finished answering: a refusal (`CLOSED`) or a lost
    /// connection is an error, never an empty or partial result.
    pub async fn read(&self, filters: Vec<Value>) -> Result<Vec<Value>> {
        timeout(self.inner.options.read_timeout, self.subscribe(filters))
            .await
            .map_err(|_| anyhow!("relay {} timed out", self.url()))?
    }

    async fn subscribe(&self, mut filters: Vec<Value>) -> Result<Vec<Value>> {
        for f in &mut filters {
            f["search"] = json!("include:spam");
        }
        let limit = match filters.as_slice() {
            [only] => only.get("limit").and_then(Value::as_u64),
            _ => None,
        };
        let any = self.inner.slots.clone().acquire_owned().await?;
        let (task, slot) = self.lane(any)?;
        let id = self.inner.next_id.fetch_add(1, Relaxed);
        let (reply, answer) = oneshot::channel();
        let subscription = Subscription {
            filters,
            limit,
            events: Vec::new(),
            sends: 0,
            reply,
            _slot: slot,
        };
        let _cancel = CancelOnDrop {
            task: task.clone(),
            id,
        };
        task.send(Command::Read(id, subscription))
            .map_err(|_| anyhow!("relay task is gone"))?;
        answer.await.map_err(|_| anyhow!("relay task is gone"))?
    }

    /// The first lane with room. Picked under the lock: slots are only freed
    /// meanwhile, never taken, so `any` guarantees the search finds one.
    fn lane(&self, any: OwnedSemaphorePermit) -> Result<(mpsc::UnboundedSender<Command>, Slot)> {
        let inner = &*self.inner;
        let mut lanes = inner.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        let (index, lane, permit) = lanes
            .iter_mut()
            .enumerate()
            .find_map(|(i, lane)| {
                let permit = lane.slots.clone().try_acquire_owned().ok()?;
                Some((i, lane, permit))
            })
            .ok_or_else(|| anyhow!("no relay connection has room"))?;
        let slot = Slot {
            _lane: permit,
            _any: any,
        };
        if let Some(task) = lane.task.as_ref().filter(|t| !t.is_closed()) {
            return Ok((task.clone(), slot));
        }
        let (task, inbox) = mpsc::unbounded_channel();
        let connection = Connection {
            spare: index > 0,
            url: inner.url.clone(),
            options: inner.options.clone(),
            stats: inner.stats.clone(),
            inbox,
            open: HashMap::new(),
        };
        lane.task = Some(task.clone());
        tokio::spawn(connection.run());
        Ok((task, slot))
    }

    /// For `/healthz`: connections open now, and ever opened. The latter growing
    /// under steady traffic means sockets aren't being kept.
    pub fn stats(&self) -> Value {
        let options = &self.inner.options;
        let max = options.max_subscriptions * options.max_connections;
        json!({
            "connected": self.inner.stats.connected.load(Relaxed),
            "connections": self.inner.stats.connections.load(Relaxed),
            "subscriptions": max.saturating_sub(self.inner.slots.available_permits()),
        })
    }
}

/// Why the task stopped using a socket.
enum End {
    /// Every client is gone.
    Unused,
    /// Under load this was a spare; now it has nothing to do.
    Idle,
    Lost(anyhow::Error),
}

/// The task's side: the socket and what is open on it.
struct Connection {
    /// Not the first: closes when idle.
    spare: bool,
    url: String,
    options: RelayOptions,
    stats: Arc<Stats>,
    inbox: mpsc::UnboundedReceiver<Command>,
    open: HashMap<u64, Subscription>,
}

impl Connection {
    async fn run(mut self) {
        loop {
            // No reads, no socket: a relay that hangs up on idle clients is
            // redialled when someone asks, not in a loop.
            while self.open.is_empty() {
                match self.inbox.recv().await {
                    Some(Command::Read(id, sub)) => self.open.insert(id, sub),
                    Some(Command::Cancel(_)) => continue,
                    None => return,
                };
            }
            let ws = match self.dial().await {
                Ok(ws) => ws,
                Err(End::Unused) => return,
                Err(End::Idle | End::Lost(_)) => continue,
            };
            self.stats.connections.fetch_add(1, Relaxed);
            self.stats.connected.fetch_add(1, Relaxed);
            let end = self.serve(ws).await;
            self.stats.connected.fetch_sub(1, Relaxed);
            match end {
                End::Unused => return,
                End::Idle => {}
                End::Lost(e) => self.lost(&e),
            }
        }
    }

    /// Open a socket while still taking commands. A failure answers the reads
    /// that were waiting for this dial; later ones get a dial of their own.
    async fn dial(&mut self) -> Result<Ws, End> {
        let waiting: Vec<u64> = self.open.keys().copied().collect();
        let url = self.url.clone();
        // `true`: no Nagle. Small writes on a long-lived socket would wait for ACKs.
        let connect = timeout(
            self.options.read_timeout,
            tokio_tungstenite::connect_async_with_config(&url, None, true),
        );
        tokio::pin!(connect);
        let result = loop {
            tokio::select! {
                done = &mut connect => break done,
                command = self.inbox.recv() => match command {
                    Some(Command::Read(id, sub)) => { self.open.insert(id, sub); }
                    Some(Command::Cancel(id)) => { self.open.remove(&id); }
                    None => return Err(End::Unused),
                },
            }
        };
        let error = match result {
            Ok(Ok((ws, _))) => return Ok(ws),
            Ok(Err(e)) => anyhow!("connecting to {url}: {e}"),
            Err(_) => anyhow!("connecting to {url} timed out"),
        };
        for id in waiting {
            self.finish(id, Err(anyhow!("{error}")));
        }
        Err(End::Lost(error))
    }

    /// Run reads over `ws` until it is lost or nobody needs it.
    async fn serve(&mut self, mut ws: Ws) -> End {
        match self.serve_inner(&mut ws).await {
            Ok(end) => {
                let _ = timeout(self.options.pong_wait, ws.close(None)).await;
                end
            }
            Err(e) => End::Lost(e),
        }
    }

    async fn serve_inner(&mut self, ws: &mut Ws) -> Result<End> {
        let RelayOptions {
            ping_every,
            pong_wait,
            ..
        } = self.options;
        let mut ping = interval_at(Instant::now() + ping_every, ping_every);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        let mut used = Instant::now();
        // Set while a ping is unanswered: when to give the socket up.
        let mut dead_at: Option<Instant> = None;

        // What was waiting for the dial, or was open on the last socket.
        let waiting: Vec<u64> = self.open.keys().copied().collect();
        for id in waiting {
            self.request(ws, id).await?;
        }

        loop {
            let mut probe = false;
            tokio::select! {
                frame = ws.next() => {
                    let Some(frame) = frame else { bail!("connection ended") };
                    heard = Instant::now();
                    dead_at = None;
                    match frame? {
                        Message::Text(t) => self.receive(ws, t.as_bytes()).await?,
                        Message::Binary(b) => self.receive(ws, &b).await?,
                        Message::Close(_) => bail!("closed by the relay"),
                        _ => {}
                    }
                }
                command = self.inbox.recv() => match command {
                    Some(Command::Read(id, sub)) => {
                        self.open.insert(id, sub);
                        used = Instant::now();
                        self.request(ws, id).await?;
                        // A socket can die without a word. Asking now, not at
                        // the next tick, lets this very read outlive it.
                        probe = heard.elapsed() > pong_wait;
                    }
                    Some(Command::Cancel(id)) => {
                        if self.open.remove(&id).is_some() {
                            self.send(ws, close(id)).await?;
                        }
                    }
                    None => return Ok(End::Unused),
                },
                // A read already in the inbox stays there for the next dial.
                _ = ping.tick() => {
                    if self.spare && self.open.is_empty() && used.elapsed() >= ping_every {
                        return Ok(End::Idle);
                    }
                    probe = true;
                }
                _ = sleep_until(dead_at.unwrap_or_else(Instant::now)), if dead_at.is_some() => {
                    bail!("no answer to a ping in {pong_wait:?}")
                }
            }
            if probe && dead_at.is_none() {
                self.send(ws, Message::Ping(Default::default())).await?;
                dead_at = Some(Instant::now() + pong_wait);
            }
        }
    }

    async fn request(&mut self, ws: &mut Ws, id: u64) -> Result<()> {
        let Some(sub) = self.open.get_mut(&id) else {
            return Ok(());
        };
        sub.sends += 1;
        let mut req = vec![json!("REQ"), json!(sub_id(id))];
        req.extend(sub.filters.iter().cloned());
        let req = Message::Text(Value::Array(req).to_string().into());
        self.send(ws, req).await
    }

    async fn receive(&mut self, ws: &mut Ws, text: &[u8]) -> Result<()> {
        let Ok(mut message) = serde_json::from_slice::<Vec<Value>>(text) else {
            return Ok(());
        };
        let kind = message.first().and_then(Value::as_str).unwrap_or("");
        if kind == "NOTICE" {
            tracing::warn!("relay {} notice: {:?}", self.url, message.get(1));
            return Ok(());
        }
        // Anything else that names no read of ours, the AUTH challenge and
        // events still in flight after a CLOSE included, is ignored.
        let Some(id) = message.get(1).and_then(read_id) else {
            return Ok(());
        };
        let Some(sub) = self.open.get_mut(&id) else {
            return Ok(());
        };
        match kind {
            "EVENT" if message.len() > 2 => {
                sub.events.push(message.swap_remove(2));
                if sub.limit.is_none_or(|l| (sub.events.len() as u64) < l) {
                    return Ok(());
                }
            }
            "EOSE" => {}
            "CLOSED" => {
                let reason = message.get(2).and_then(Value::as_str).unwrap_or("");
                let error = anyhow!("relay {} refused the read: {reason:?}", self.url);
                self.finish(id, Err(error));
                return Ok(());
            }
            _ => return Ok(()),
        }
        let events = std::mem::take(&mut sub.events);
        self.finish(id, Ok(events));
        self.send(ws, close(id)).await
    }

    /// Bounded: a dead peer whose buffers are full would otherwise block every read.
    async fn send(&self, ws: &mut Ws, message: Message) -> Result<()> {
        let wait = self.options.pong_wait;
        match timeout(wait, ws.send(message)).await {
            Ok(sent) => Ok(sent?),
            Err(_) => bail!("sending stalled for {wait:?}"),
        }
    }

    fn finish(&mut self, id: u64, answer: Result<Vec<Value>>) {
        if let Some(sub) = self.open.remove(&id) {
            let _ = sub.reply.send(answer);
        }
    }

    /// The socket is gone: fail reads that already had their resend, and keep
    /// the rest, from scratch, for the next one.
    fn lost(&mut self, error: &anyhow::Error) {
        if self.open.is_empty() {
            tracing::debug!("relay {} connection lost while idle: {error}", self.url);
            return;
        }
        tracing::warn!(
            "relay {} connection lost with {} reads open: {error}",
            self.url,
            self.open.len()
        );
        let spent: Vec<u64> = self
            .open
            .iter()
            .filter(|(_, sub)| sub.sends >= MAX_SENDS)
            .map(|(id, _)| *id)
            .collect();
        for id in spent {
            let error = anyhow!("relay {} connection lost: {error}", self.url);
            self.finish(id, Err(error));
        }
        for sub in self.open.values_mut() {
            sub.events.clear();
        }
    }
}

fn sub_id(id: u64) -> String {
    format!("og-{id}")
}

fn read_id(sub_id: &Value) -> Option<u64> {
    sub_id.as_str()?.strip_prefix("og-")?.parse().ok()
}

fn close(id: u64) -> Message {
    Message::Text(json!(["CLOSE", sub_id(id)]).to_string().into())
}
