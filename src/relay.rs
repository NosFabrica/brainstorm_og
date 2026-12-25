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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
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

/// After a failed dial, how long reads fail at once instead of dialling again.
/// Under the entity retry pause, so that retry gets a dial of its own.
const DIAL_BACKOFF: Duration = Duration::from_secs(1);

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
    /// How long one `partial:` notice speaks for. The search relay sends it once
    /// per connection in this time, however many reads it answers in part.
    pub partial_for: Duration,
}

impl RelayOptions {
    pub fn new(read_timeout: Duration, max_subscriptions: usize) -> Self {
        RelayOptions {
            read_timeout,
            max_subscriptions,
            ping_every: Duration::from_secs(25),
            pong_wait: read_timeout / 2,
            partial_for: Duration::from_secs(10 * 60),
        }
    }
}

/// What the relay sent for a read.
#[derive(Debug, Default)]
pub struct Answer {
    pub events: Vec<Value>,
    /// The relay may be holding events back: one that is absent here may still
    /// exist, and one that is here may have a newer version.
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
    /// While set and ahead, answers are partial. Shared by all connections: it
    /// is the relay's index that is out, not one socket.
    partial_until: Mutex<Option<Instant>>,
    /// Why the last dial failed, and until when that answers for new reads.
    unreachable: Mutex<Option<(Instant, String)>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Stats {
    fn partial(&self) -> bool {
        lock(&self.partial_until).is_some_and(|until| Instant::now() < until)
    }

    /// The last dial's failure, while it is too fresh to try again.
    fn unreachable(&self) -> Option<String> {
        let unreachable = lock(&self.unreachable);
        let (until, why) = unreachable.as_ref()?;
        (Instant::now() < *until).then(|| why.clone())
    }
}

enum Command {
    Read(u64, Subscription),
    /// The reader is gone: close its subscription, if it is still open.
    Cancel(u64),
}

struct Subscription {
    filters: Vec<Value>,
    events: Vec<Value>,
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
    pub fn new(url: impl Into<String>, mut options: RelayOptions) -> Self {
        // With no slot, no connection would ever have room.
        options.max_subscriptions = options.max_subscriptions.max(1);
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
        if let Some(why) = self.inner.stats.unreachable() {
            bail!("{why}");
        }
        let (task, slot) = self.lane();
        let id = self.inner.next_id.fetch_add(1, Relaxed);
        let (reply, answer) = oneshot::channel();
        let subscription = Subscription {
            filters,
            events: Vec::new(),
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
        let mut lanes = lock(&self.inner.lanes);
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

    fn spawn_lane(&self, spare: bool) -> Lane {
        let (task, inbox) = mpsc::unbounded_channel();
        let slots = Arc::new(Semaphore::new(self.inner.options.max_subscriptions));
        let connection = Connection {
            spare: spare.then(|| (Arc::downgrade(&self.inner), slots.clone())),
            url: self.inner.url.clone(),
            options: self.inner.options.clone(),
            stats: self.inner.stats.clone(),
            inbox,
            open: HashMap::new(),
        };
        tokio::spawn(connection.run());
        Lane { task, slots }
    }

    /// For `/healthz`: connections open now, and ever opened. The latter growing
    /// under steady traffic means sockets aren't being kept.
    pub fn stats(&self) -> Value {
        let max = self.inner.options.max_subscriptions;
        let taken = |lane: &Lane| max.saturating_sub(lane.slots.available_permits());
        let subscriptions: usize = lock(&self.inner.lanes).iter().map(taken).sum();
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
    /// Set on all but the first, which go when idle: the client to leave, and
    /// this lane's slots.
    spare: Option<(Weak<Inner>, Arc<Semaphore>)>,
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
                if self.retire() {
                    return;
                }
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

    /// Take a spare lane off the client, unless a read is on its way to it.
    /// Slots are taken under the same lock, so one free of them stays free.
    fn retire(&self) -> bool {
        let Some((client, slots)) = &self.spare else {
            return false;
        };
        let Some(client) = client.upgrade() else {
            return true;
        };
        let mut lanes = lock(&client.lanes);
        let idle = slots.available_permits() == self.options.max_subscriptions;
        if idle {
            lanes.retain(|lane| !Arc::ptr_eq(&lane.slots, slots));
        }
        idle
    }

    /// Open a socket while still taking commands. A failure answers every read
    /// waiting here, and new ones for a moment after.
    async fn dial(&mut self) -> Result<Ws, End> {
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
            Ok(Ok(ws)) => {
                *lock(&self.stats.unreachable) = None;
                return Ok(ws);
            }
            Ok(Err(e)) => anyhow!("connecting to {url}: {e}"),
            Err(_) => anyhow!("connecting to {url} timed out"),
        };
        let until = Instant::now() + DIAL_BACKOFF;
        *lock(&self.stats.unreachable) = Some((until, error.to_string()));
        let waiting: Vec<u64> = self.open.keys().copied().collect();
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
                        // A socket can die without a word, however recently it
                        // was heard. Asking now, not at the next tick, lets
                        // this very read outlive it.
                        probe = true;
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
                    if self.spare.is_some() && self.open.is_empty() && used.elapsed() >= ping_every {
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
            // names no subscription and isn't repeated for the reads after it.
            if text.starts_with("partial:") {
                let until = Instant::now() + self.options.partial_for;
                *lock(&self.stats.partial_until) = Some(until);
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
                sub.events.push(message.swap_remove(2));
                return Ok(());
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
        let partial = self.stats.partial();
        self.finish(id, Ok(Answer { events, partial }));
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
            sub.events.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spare_lanes_are_removed_when_idle() {
        // Listening, never answering: every read holds its slot.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let client = RelayClient::new(url, RelayOptions::new(Duration::from_millis(200), 1));
        let lanes = || lock(&client.inner.lanes).len();
        let reads = futures_util::future::join_all((0..5).map(|_| client.read(vec![json!({})])));
        let watch = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            lanes()
        };
        let (reads, during) = tokio::join!(reads, watch);
        assert!(reads.iter().all(Result::is_err));
        assert_eq!(during, 5);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(lanes(), 1);
    }
}
