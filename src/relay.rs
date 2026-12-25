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
//! Relays cap subscriptions per connection, so when every open one is full, and
//! only then, a read opens another. There is no limit on how many: queueing
//! behind one makes reads time out exactly when the relay is slow. The extra
//! ones close again once idle.

use anyhow::{anyhow, bail, Result};
use futures_util::{future::select_ok, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval_at, sleep_until, timeout, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Times a read is put on a socket before a drop fails it: once, and once more
/// if the connection under it goes away.
const MAX_SENDS: u8 = 2;

#[derive(Clone, Debug)]
pub struct RelayOptions {
    /// Whole budget of one read: dialling and any resend included.
    pub read_timeout: Duration,
    /// Open subscriptions per connection. Relays refuse REQs over their own
    /// `max_subscriptions` (NIP-11), so stay under it.
    pub max_subscriptions: usize,
    /// Keeps an idle socket open through the proxies in between.
    pub ping_every: Duration,
    /// Silence after a ping that means the socket is dead. Well under
    /// `read_timeout`, so a read that lands on a dead one still has time to redial.
    pub pong_wait: Duration,
}

impl RelayOptions {
    pub fn new(read_timeout: Duration, max_subscriptions: usize) -> Self {
        RelayOptions {
            read_timeout,
            max_subscriptions,
            ping_every: Duration::from_secs(25),
            pong_wait: read_timeout / 2,
        }
    }
}

/// What the relay sent for a read.
#[derive(Debug, Default)]
pub struct Answer {
    pub events: Vec<Value>,
    /// The relay said it may be holding events back, so what is absent here
    /// may still exist.
    pub partial: bool,
}

/// Handle to the shared connections. Clones share them.
#[derive(Clone)]
pub struct RelayClient {
    inner: Arc<Inner>,
}

struct Inner {
    url: String,
    options: RelayOptions,
    /// Filled from the front and grown when all are full, so the later ones are
    /// used only under load.
    lanes: Mutex<Vec<Lane>>,
    next_id: AtomicU64,
    stats: Arc<Stats>,
}

/// One connection's place, whether or not it is open.
struct Lane {
    /// The connection task's inbox.
    task: mpsc::UnboundedSender<Command>,
    /// Held by a read until its subscription is closed.
    slots: Arc<Semaphore>,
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
    answer: Answer,
    sends: u8,
    reply: oneshot::Sender<Result<Answer>>,
    slot: OwnedSemaphorePermit,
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
                lanes: Mutex::default(),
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
    /// connection is an error, never an empty result.
    pub async fn read(&self, filters: Vec<Value>) -> Result<Answer> {
        timeout(self.inner.options.read_timeout, self.subscribe(filters))
            .await
            .map_err(|_| anyhow!("relay {} timed out", self.url()))?
    }

    async fn subscribe(&self, mut filters: Vec<Value>) -> Result<Answer> {
        for f in &mut filters {
            f["search"] = json!("include:spam");
        }
        let limit = match filters.as_slice() {
            [only] => only.get("limit").and_then(Value::as_u64),
            _ => None,
        };
        let (task, slot) = self.lane();
        let id = self.inner.next_id.fetch_add(1, Relaxed);
        let (reply, answer) = oneshot::channel();
        let subscription = Subscription {
            filters,
            limit,
            answer: Answer::default(),
            sends: 0,
            reply,
            slot,
        };
        let _cancel = CancelOnDrop {
            task: task.clone(),
            id,
        };
        task.send(Command::Read(id, subscription))
            .map_err(|_| anyhow!("relay task is gone"))?;
        answer.await.map_err(|_| anyhow!("relay task is gone"))?
    }

    /// The first lane with room, or a new one. Spawned here, not in `new`, so
    /// building the client needs no runtime.
    fn lane(&self) -> (mpsc::UnboundedSender<Command>, OwnedSemaphorePermit) {
        let mut lanes = self.lanes();
        // A task only ends early by panicking; its lane is no use after that.
        lanes.retain(|lane| !lane.task.is_closed());
        loop {
            for lane in lanes.iter() {
                if let Ok(slot) = lane.slots.clone().try_acquire_owned() {
                    return (lane.task.clone(), slot);
                }
            }
            let spare = !lanes.is_empty();
            lanes.push(self.spawn_lane(spare));
        }
    }

    fn lanes(&self) -> MutexGuard<'_, Vec<Lane>> {
        self.inner
            .lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn_lane(&self, spare: bool) -> Lane {
        let (task, inbox) = mpsc::unbounded_channel();
        let connection = Connection {
            spare,
            url: self.inner.url.clone(),
            options: self.inner.options.clone(),
            stats: self.inner.stats.clone(),
            inbox,
            open: HashMap::new(),
        };
        tokio::spawn(connection.run());
        Lane {
            task,
            slots: Arc::new(Semaphore::new(self.inner.options.max_subscriptions)),
        }
    }

    /// For `/healthz`: connections open now, and ever opened. The latter growing
    /// under steady traffic means sockets aren't being kept.
    pub fn stats(&self) -> Value {
        let max = self.inner.options.max_subscriptions;
        let taken = |lane: &Lane| max.saturating_sub(lane.slots.available_permits());
        let subscriptions: usize = self.lanes().iter().map(taken).sum();
        json!({
            "connected": self.inner.stats.connected.load(Relaxed),
            "connections": self.inner.stats.connections.load(Relaxed),
            "subscriptions": subscriptions,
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
        let read_timeout = self.options.read_timeout;
        let connect = timeout(read_timeout, connect(&url, read_timeout / 4));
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
            Ok(Ok(ws)) => return Ok(ws),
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
            let text = message.get(1).and_then(Value::as_str).unwrap_or("");
            tracing::warn!("relay {} notice: {text:?}", self.url);
            // The search relay's word for "part of my index is unreachable". It
            // comes before the EOSE but names no subscription, so every open
            // read is suspect.
            if text.starts_with("partial:") {
                for sub in self.open.values_mut() {
                    sub.answer.partial = true;
                }
            }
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
                sub.answer.events.push(message.swap_remove(2));
                if sub
                    .limit
                    .is_none_or(|l| (sub.answer.events.len() as u64) < l)
                {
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
        let answer = std::mem::take(&mut sub.answer);
        self.finish(id, Ok(answer));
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

    fn finish(&mut self, id: u64, answer: Result<Answer>) {
        if let Some(sub) = self.open.remove(&id) {
            // First, or the reader's next read could find this lane still full.
            drop(sub.slot);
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
            sub.answer = Answer::default();
        }
    }
}

/// Dial, and dial again alongside if the first is still silent after `hedge`:
/// every read of a lane waits on this, so one lost SYN must not fail them all.
async fn connect(url: &str, hedge: Duration) -> Result<Ws, tungstenite::Error> {
    // `true`: no Nagle. Small writes on a long-lived socket would wait for ACKs.
    let dial = || {
        Box::pin(tokio_tungstenite::connect_async_with_config(
            url, None, true,
        ))
    };
    let mut first = dial();
    let (ws, _) = match timeout(hedge, &mut first).await {
        Ok(done) => done?,
        Err(_) => select_ok([first, dial()]).await?.0,
    };
    Ok(ws)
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
