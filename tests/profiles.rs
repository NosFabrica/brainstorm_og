//! Kind-0 reads shared between the pages that need them.

mod common;

use brainstorm_og::profiles::Profiles;
use brainstorm_og::relay::{RelayClient, RelayOptions};
use common::relay::StubRelay;
use serde_json::{json, Value};
use std::time::Duration;

fn hex(c: char) -> String {
    c.to_string().repeat(64)
}

fn kind0(pubkey: &str, name: &str) -> Value {
    json!({
        "id": "0".repeat(64), "pubkey": pubkey, "kind": 0, "created_at": 1, "tags": [],
        "content": json!({ "name": name }).to_string(),
    })
}

fn profiles(relay: &StubRelay, ttl_ms: u64, missing_ms: u64) -> Profiles {
    let client = RelayClient::new(
        &*relay.url,
        RelayOptions::new(Duration::from_millis(500), 40),
    );
    Profiles::new(
        client,
        Duration::from_millis(ttl_ms),
        Duration::from_millis(missing_ms),
    )
}

/// The `authors` of every kind-0 REQ sent.
fn asked(relay: &StubRelay) -> Vec<Value> {
    let filters = relay.filters_with("authors");
    filters.iter().map(|f| f["authors"].clone()).collect()
}

#[tokio::test]
async fn only_profiles_not_held_yet_are_asked_for() {
    let (a, b) = (hex('a'), hex('b'));
    let relay = StubRelay::start(vec![kind0(&a, "alice"), kind0(&b, "bob")]).await;
    let p = profiles(&relay, 60_000, 60_000);
    assert_eq!(p.get(&a).await.unwrap().name.as_deref(), Some("alice"));
    // Case doesn't make it another person.
    let found = p.get_many(&[a.to_uppercase(), b.clone()]).await.profiles;
    assert_eq!(found[&a].name.as_deref(), Some("alice"));
    assert_eq!(found[&b].name.as_deref(), Some("bob"));
    p.get_many(&[a.clone(), b.clone()]).await;
    assert_eq!(asked(&relay), [json!([a]), json!([b])]);
}

#[tokio::test]
async fn overlapping_concurrent_reads_ask_once() {
    let (a, b, c) = (hex('a'), hex('b'), hex('c'));
    let relay = StubRelay::start(vec![
        kind0(&a, "alice"),
        kind0(&b, "bob"),
        kind0(&c, "carol"),
    ])
    .await;
    let p = profiles(&relay, 60_000, 60_000);
    let (one, two) = ([a.clone(), b.clone()], [b.clone(), c.clone()]);
    let (one, two) = tokio::join!(p.get_many(&one), p.get_many(&two));
    assert_eq!((one.profiles.len(), two.profiles.len()), (2, 2));
    let mut authors: Vec<Value> = asked(&relay)
        .iter()
        .flat_map(|a| a.as_array().unwrap().clone())
        .collect();
    authors.sort_by_key(Value::to_string);
    assert_eq!(authors, [json!(a), json!(b), json!(c)]);
}

#[tokio::test]
async fn a_caller_leaving_does_not_fail_the_ones_that_joined() {
    let a = hex('a');
    let relay = StubRelay::start(vec![kind0(&a, "alice")]).await;
    let p = profiles(&relay, 60_000, 60_000);
    let (p1, a1) = (p.clone(), a.clone());
    let first = tokio::spawn(async move { p1.get(&a1).await });
    tokio::task::yield_now().await;
    first.abort();
    assert!(p.get(&a).await.is_some());
    assert_eq!(asked(&relay).len(), 1);
}

#[tokio::test]
async fn profiles_expire_and_missing_ones_sooner() {
    let (a, b) = (hex('a'), hex('b'));
    let relay = StubRelay::start(vec![kind0(&a, "alice")]).await;
    let p = profiles(&relay, 600, 100);
    let both = [a.clone(), b.clone()];
    assert_eq!(p.get_many(&both).await.profiles.len(), 1);
    assert!(p.get(&b).await.is_none());
    assert_eq!(asked(&relay).len(), 1, "a miss is remembered too");

    relay.push(kind0(&b, "bob"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(p.get_many(&both).await.profiles.len(), 2);
    assert_eq!(asked(&relay)[1], json!([b]));

    tokio::time::sleep(Duration::from_millis(700)).await;
    p.get(&a).await;
    assert_eq!(asked(&relay).len(), 3);
}

#[tokio::test]
async fn a_failed_read_is_not_remembered() {
    let a = hex('a');
    let relay = StubRelay::start(vec![kind0(&a, "alice")]).await;
    relay.stall("authors", 1);
    let p = profiles(&relay, 60_000, 60_000);
    let found = p.get_many(std::slice::from_ref(&a)).await;
    assert!(found.profiles.is_empty() && found.unsure);
    let found = p.get_many(&[a]).await;
    assert!(found.profiles.len() == 1 && !found.unsure);
}

#[tokio::test]
async fn a_profile_read_again_is_kept_again() {
    let a = hex('a');
    let relay = StubRelay::start(vec![kind0(&a, "alice")]).await;
    let p = profiles(&relay, 300, 300);
    for reads in 1..=3 {
        p.get(&a).await;
        p.get(&a).await;
        assert_eq!(asked(&relay).len(), reads);
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

#[tokio::test]
async fn a_profile_that_turns_up_is_kept_like_any_other() {
    let a = hex('a');
    let relay = StubRelay::start(vec![]).await;
    let p = profiles(&relay, 60_000, 50);
    assert!(p.get(&a).await.is_none());
    relay.push(kind0(&a, "alice"));
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(p.get(&a).await.is_some());
    }
    assert_eq!(asked(&relay).len(), 2);
}

#[tokio::test]
async fn a_profile_absent_from_a_partial_answer_is_not_taken_for_missing() {
    let a = hex('a');
    let relay = StubRelay::start(vec![kind0(&a, "alice")]).await;
    relay.set_partial(Some("authors"));
    let p = profiles(&relay, 60_000, 60_000);
    let found = p.get_many(std::slice::from_ref(&a)).await;
    assert!(found.profiles.is_empty() && found.unsure);
    // Not announced again, on this connection, and no less partial.
    let found = p.get_many(std::slice::from_ref(&a)).await;
    assert!(found.profiles.is_empty() && found.unsure);
    relay.set_partial(None);
    let found = p.get_many(&[a]).await;
    assert!(
        found.profiles.len() == 1 && found.unsure,
        "maybe not the newest"
    );
}
