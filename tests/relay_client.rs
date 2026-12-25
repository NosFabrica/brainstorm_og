//! The shared relay connection, against a relay the test drives frame by frame.

use brainstorm_og::relay::{Answer, RelayClient, RelayOptions};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

const WAIT: Duration = Duration::from_secs(5);

struct Relay(TcpListener);

struct Socket(WebSocketStream<TcpStream>);

impl Relay {
    async fn start() -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        (Relay(listener), url)
    }

    async fn accept(&self) -> Socket {
        let (tcp, _) = timeout(WAIT, self.0.accept())
            .await
            .expect("no connection")
            .unwrap();
        Socket(tokio_tungstenite::accept_async(tcp).await.unwrap())
    }

    async fn assert_no_dial(&self) {
        let dial = timeout(Duration::from_millis(100), self.0.accept()).await;
        assert!(dial.is_err(), "an unexpected connection");
    }
}

impl Socket {
    /// Next message of `kind`, and its sub id.
    async fn expect(&mut self, kind: &str) -> (String, Value) {
        loop {
            let frame = timeout(WAIT, self.0.next()).await;
            match frame.unwrap_or_else(|_| panic!("no {kind}")) {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    assert_eq!(v[0], kind, "{v}");
                    return (v[1].as_str().unwrap().into(), v[2].clone());
                }
                Some(Ok(_)) => continue,
                other => panic!("wanted {kind}, got {other:?}"),
            }
        }
    }

    async fn assert_quiet(&mut self) {
        let frame = timeout(Duration::from_millis(100), self.0.next()).await;
        assert!(frame.is_err(), "unexpected {frame:?}");
    }

    async fn send(&mut self, v: Value) {
        self.0
            .send(Message::Text(v.to_string().into()))
            .await
            .unwrap();
    }

    async fn event(&mut self, sub: &str, content: &str) {
        self.send(json!(["EVENT", sub, { "content": content }]))
            .await;
    }

    async fn eose(&mut self, sub: &str) {
        self.send(json!(["EOSE", sub])).await;
    }
}

fn options(read_ms: u64) -> RelayOptions {
    RelayOptions::new(Duration::from_millis(read_ms), 40)
}

type Read = tokio::task::JoinHandle<anyhow::Result<Answer>>;

/// A read of `ids: [name]`, which is how the test tells REQs apart.
fn read(client: &RelayClient, name: &str) -> Read {
    let (client, filter) = (client.clone(), json!({ "ids": [name] }));
    tokio::spawn(async move { client.read(vec![filter]).await })
}

async fn contents(read: Read) -> Vec<String> {
    let events = read.await.unwrap().unwrap().events;
    events
        .iter()
        .map(|e| e["content"].as_str().unwrap().into())
        .collect()
}

#[tokio::test]
async fn interleaved_reads_share_a_socket_and_get_their_own_events() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(5000));
    let (a, b) = (read(&client, "a"), read(&client, "b"));
    let mut ws = relay.accept().await;
    ws.send(json!(["AUTH", "challenge"])).await;

    let (one, filter) = ws.expect("REQ").await;
    let (two, _) = ws.expect("REQ").await;
    assert_ne!(one, two);
    let (sub_a, sub_b) = if filter["ids"][0] == "a" {
        (one, two)
    } else {
        (two, one)
    };
    ws.event(&sub_a, "a1").await;
    ws.event(&sub_b, "b1").await;
    ws.event("og-999", "nobody's").await;
    ws.event(&sub_a, "a2").await;
    ws.eose(&sub_b).await;
    assert_eq!(contents(b).await, ["b1"]);
    assert_eq!(ws.expect("CLOSE").await.0, sub_b);
    ws.eose(&sub_a).await;
    assert_eq!(contents(a).await, ["a1", "a2"]);
    assert_eq!(ws.expect("CLOSE").await.0, sub_a);

    // A later read finds the socket still there.
    let c = read(&client, "c");
    let (sub_c, _) = ws.expect("REQ").await;
    ws.eose(&sub_c).await;
    assert!(contents(c).await.is_empty());
    relay.assert_no_dial().await;
    assert_eq!(client.stats()["connections"], 1);
    assert_eq!(client.stats()["connected"], 1);
}

#[tokio::test]
async fn a_read_nobody_waits_for_is_closed() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(300));
    let slow = read(&client, "slow");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    let error = slow.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("timed out"), "{error}");
    assert_eq!(ws.expect("CLOSE").await.0, sub);

    let dropped = read(&client, "dropped");
    let (sub, _) = ws.expect("REQ").await;
    dropped.abort();
    assert_eq!(ws.expect("CLOSE").await.0, sub);
    assert_eq!(client.stats()["subscriptions"], 0);
}

#[tokio::test]
async fn a_refused_read_is_an_error_not_an_empty_answer() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(5000));
    let r = read(&client, "a");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.event(&sub, "partial").await;
    ws.send(json!(["CLOSED", sub, "error: busy"])).await;
    let error = r.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("error: busy"), "{error}");
    ws.assert_quiet().await; // the relay closed it; no CLOSE from us
}

#[tokio::test]
async fn a_partial_notice_speaks_for_the_reads_after_it() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(
        url,
        RelayOptions {
            partial_for: Duration::from_millis(300),
            ..options(5000)
        },
    );
    let a = read(&client, "a");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.send(json!(["NOTICE", "something else"])).await;
    ws.eose(&sub).await;
    assert!(!a.await.unwrap().unwrap().partial);
    ws.expect("CLOSE").await;

    for (pause, notice, partial) in [(0, true, true), (0, false, true), (400, false, false)] {
        tokio::time::sleep(Duration::from_millis(pause)).await;
        let r = read(&client, "b");
        let (sub, _) = ws.expect("REQ").await;
        // The event first, as the relay sends it: it must not end the read.
        ws.event(&sub, "x").await;
        if notice {
            ws.send(json!(["NOTICE", "partial: index unreachable"]))
                .await;
        }
        ws.eose(&sub).await;
        let answer = r.await.unwrap().unwrap();
        assert_eq!((answer.events.len(), answer.partial), (1, partial));
        ws.expect("CLOSE").await;
    }
}

#[tokio::test]
async fn a_failed_dial_answers_for_the_reads_right_after() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(5000));
    let r = read(&client, "a");
    drop(relay.0.accept().await.unwrap()); // no handshake: the dial fails
    assert!(r.await.unwrap().is_err());
    for _ in 0..50 {
        assert!(client.read(vec![json!({})]).await.is_err());
    }
    relay.assert_no_dial().await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let r = read(&client, "b");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.eose(&sub).await;
    assert!(contents(r).await.is_empty());
}

#[tokio::test]
async fn no_subscriptions_allowed_still_means_one() {
    let client = RelayClient::new("ws://127.0.0.1:1", RelayOptions::new(WAIT, 0));
    assert!(client.read(vec![json!({})]).await.is_err());
}

#[tokio::test]
async fn a_dial_that_hangs_is_raced_by_another() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(2000));
    let r = read(&client, "a");
    // Accepted, never answered: as good as a lost SYN.
    let _hung = timeout(WAIT, relay.0.accept()).await.unwrap().unwrap();
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.event(&sub, "x").await;
    ws.eose(&sub).await;
    assert_eq!(contents(r).await, ["x"]);
}

#[tokio::test]
async fn reads_open_when_the_socket_drops_start_over_on_a_new_one() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(5000));
    let r = read(&client, "a");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.event(&sub, "x").await;
    drop(ws);

    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.event(&sub, "x").await;
    ws.eose(&sub).await;
    assert_eq!(contents(r).await, ["x"]); // once, not twice
}

#[tokio::test]
async fn a_second_drop_fails_the_read() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(5000));
    let r = read(&client, "a");
    for _ in 0..2 {
        let mut ws = relay.accept().await;
        ws.expect("REQ").await;
    }
    let error = r.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("connection lost"), "{error}");
    relay.assert_no_dial().await;
}

#[tokio::test]
async fn an_idle_drop_is_redialled_only_by_the_next_read() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, options(5000));
    for _ in 0..2 {
        let r = read(&client, "a");
        let mut ws = relay.accept().await;
        let (sub, _) = ws.expect("REQ").await;
        ws.eose(&sub).await;
        assert!(contents(r).await.is_empty());
        ws.expect("CLOSE").await;
        drop(ws);
        relay.assert_no_dial().await;
    }
}

#[tokio::test]
async fn a_read_on_a_silently_dead_socket_still_succeeds() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(
        url,
        RelayOptions {
            pong_wait: Duration::from_millis(200),
            ..options(5000)
        },
    );
    let r = read(&client, "a");
    let mut dead = relay.accept().await;
    let (sub, _) = dead.expect("REQ").await;
    dead.eose(&sub).await;
    r.await.unwrap().unwrap();
    // From here `dead` is open but never read, so it answers no ping. It was
    // heard only just now, which must not count for anything.

    let r = read(&client, "b");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.event(&sub, "b").await;
    ws.eose(&sub).await;
    assert_eq!(contents(r).await, ["b"]);
}

#[tokio::test]
async fn an_idle_socket_is_pinged() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(
        url,
        RelayOptions {
            ping_every: Duration::from_millis(50),
            ..options(5000)
        },
    );
    let r = read(&client, "a");
    let mut ws = relay.accept().await;
    let (sub, _) = ws.expect("REQ").await;
    ws.eose(&sub).await;
    r.await.unwrap().unwrap();
    ws.expect("CLOSE").await;
    let frame = timeout(WAIT, ws.0.next()).await.unwrap();
    assert!(matches!(frame, Some(Ok(Message::Ping(_)))), "{frame:?}");
}

#[tokio::test]
async fn a_freed_subscription_is_reused_before_another_connection() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(url, RelayOptions::new(WAIT, 1));
    let first = read(&client, "0");
    let mut ws = relay.accept().await;
    let (mut sub, _) = ws.expect("REQ").await;
    let mut open = first;
    for name in ["1", "2", "3"] {
        ws.eose(&sub).await;
        open.await.unwrap().unwrap();
        open = read(&client, name);
        // Closed on the wire too before its place is taken.
        assert_eq!(ws.expect("CLOSE").await.0, sub);
        sub = ws.expect("REQ").await.0;
    }
    relay.assert_no_dial().await;
}

#[tokio::test]
async fn connections_grow_with_load_and_close_when_idle() {
    let (relay, url) = Relay::start().await;
    let client = RelayClient::new(
        url,
        RelayOptions {
            ping_every: Duration::from_millis(200),
            ..RelayOptions::new(WAIT, 1)
        },
    );
    // One at a time, so the first socket accepted is the first lane's.
    let (mut reads, mut sockets) = (Vec::new(), Vec::new());
    for name in ["a", "b", "c", "d", "e", "f"] {
        reads.push(read(&client, name));
        let mut ws = relay.accept().await;
        let (sub, _) = ws.expect("REQ").await;
        sockets.push((ws, sub));
    }
    assert_eq!(client.stats()["connected"], 6);
    assert_eq!(client.stats()["subscriptions"], 6);
    for (ws, sub) in &mut sockets {
        ws.eose(sub).await;
    }
    for r in reads {
        r.await.unwrap().unwrap();
    }

    let mut sockets = sockets.into_iter().map(|(ws, _)| ws);
    // Keep the first answering pings while the spares run out of use.
    let mut first = sockets.next().unwrap();
    let first = tokio::spawn(async move {
        first.expect("CLOSE").await;
        first.expect("REQ").await;
        first
    });
    let closing = sockets.map(|mut ws| async move {
        while !matches!(ws.0.next().await, Some(Ok(Message::Close(_))) | None) {}
    });
    timeout(WAIT, futures_util::future::join_all(closing))
        .await
        .expect("a spare stayed open");
    // The close frame goes out just before the count drops.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(client.stats()["connected"], 1);

    let again = read(&client, "g");
    first.await.unwrap(); // it went to the first
    again.abort();
    relay.assert_no_dial().await;
}

#[tokio::test]
async fn an_unreachable_relay_fails_reads_at_once() {
    let client = RelayClient::new("ws://127.0.0.1:1", options(5000));
    for _ in 0..2 {
        let error = timeout(Duration::from_secs(2), client.read(vec![json!({})]))
            .await
            .expect("waited out the timeout")
            .unwrap_err()
            .to_string();
        assert!(error.contains("connecting to"), "{error}");
    }
}
