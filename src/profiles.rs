//! Kind-0 profiles by pubkey, shared by profile cards, author strips and the
//! names in note text.
//!
//! The card caches are per page, so they do nothing for the reads pages have in
//! common: many notes mention the same few people. A profile is therefore kept
//! briefly on its own, and one that is already being fetched is waited for
//! rather than asked for again.

use futures_util::future::{BoxFuture, FutureExt, Shared};
use moka::future::Cache;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

use crate::data::ProfileMeta;
use crate::event::Event;
use crate::relay::RelayClient;

/// Relays accept megabytes of kind-0 content, so the cache is bounded by size.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Entry {
    /// `None`: the relay answered and has no usable kind-0.
    meta: Option<Arc<ProfileMeta>>,
    /// From a partial answer, so there may be a newer one.
    unsure: bool,
}
/// What one REQ found, or `None` if it failed. A pubkey the relay could not
/// answer for is left out.
type Batch = Shared<BoxFuture<'static, Option<Arc<HashMap<String, Entry>>>>>;
type InFlight = Arc<Mutex<HashMap<String, Batch>>>;

#[derive(Clone)]
pub struct Profiles {
    relay: RelayClient,
    cache: Cache<String, Entry>,
    in_flight: InFlight,
}

/// What [`Profiles::get_many`] came back with.
pub struct Found {
    /// By lowercase pubkey. One the relay doesn't have is absent.
    pub profiles: HashMap<String, Arc<ProfileMeta>>,
    /// A read failed or was partial: an absent one may exist after all, or one
    /// that is here have a newer version.
    pub unsure: bool,
}

struct Expiry {
    found: Duration,
    missing: Duration,
}

impl moka::Expiry<String, Entry> for Expiry {
    fn expire_after_create(&self, _: &String, entry: &Entry, _: Instant) -> Option<Duration> {
        Some(if entry.meta.is_some() && !entry.unsure {
            self.found
        } else {
            self.missing
        })
    }

    /// The new entry's own time: moka's default would keep the old one's.
    fn expire_after_update(
        &self,
        key: &String,
        entry: &Entry,
        now: Instant,
        _left: Option<Duration>,
    ) -> Option<Duration> {
        self.expire_after_create(key, entry, now)
    }
}

fn weight(pubkey: &str, entry: &Entry) -> u32 {
    let fields = entry.meta.as_ref().map_or(0, |m| {
        [&m.name, &m.display_name, &m.picture, &m.about, &m.nip05]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum()
    });
    let fixed = std::mem::size_of::<ProfileMeta>() + pubkey.len();
    (fixed + fields).min(u32::MAX as usize) as u32
}

impl Profiles {
    /// A missing profile is kept for `missing`. Keep it short: a provisional
    /// card drawn from it lives on for its own TTL, so the two add up.
    pub fn new(relay: RelayClient, ttl: Duration, missing: Duration) -> Self {
        Profiles {
            relay,
            cache: Cache::builder()
                .weigher(|pubkey: &String, entry| weight(pubkey, entry))
                .max_capacity(MAX_BYTES)
                .expire_after(Expiry {
                    found: ttl,
                    missing: missing.min(ttl),
                })
                .build(),
            in_flight: Arc::default(),
        }
    }

    pub fn cache(&self) -> &Cache<String, Entry> {
        &self.cache
    }

    pub async fn get(&self, pubkey: &str) -> Option<Arc<ProfileMeta>> {
        let key = pubkey.to_lowercase();
        self.get_many(std::slice::from_ref(&key))
            .await
            .profiles
            .remove(&key)
    }

    /// Whatever is neither cached nor on its way is asked for in one REQ.
    pub async fn get_many(&self, pubkeys: &[String]) -> Found {
        let mut profiles = HashMap::new();
        let mut unsure = false;
        let mut absent = Vec::new();
        let mut entries = Vec::new();
        for key in pubkeys.iter().map(|pk| pk.to_lowercase()) {
            match self.cache.get(&key).await {
                Some(entry) => entries.push((key, entry)),
                None if absent.contains(&key) => {}
                None => absent.push(key),
            }
        }
        for (key, batch) in self.join_or_start(absent) {
            match batch.await.as_ref().and_then(|b| b.get(&key)) {
                Some(entry) => entries.push((key, entry.clone())),
                None => unsure = true,
            }
        }
        for (key, entry) in entries {
            unsure |= entry.unsure;
            if let Some(meta) = entry.meta {
                profiles.insert(key, meta);
            }
        }
        Found { profiles, unsure }
    }

    /// The read each key is on, starting one for those that have none.
    fn join_or_start(&self, keys: Vec<String>) -> Vec<(String, Batch)> {
        let (answer, waiting) = oneshot::channel();
        let batch = async move { waiting.await.ok().flatten() }.boxed().shared();
        let (mut joined, mut unasked) = (Vec::new(), Vec::new());
        {
            let mut in_flight = lock(&self.in_flight);
            for key in keys {
                let on = in_flight.entry(key.clone()).or_insert_with(|| {
                    unasked.push(key.clone());
                    batch.clone()
                });
                joined.push((key, on.clone()));
            }
        }
        if !unasked.is_empty() {
            let landing = Landing {
                in_flight: self.in_flight.clone(),
                keys: unasked,
            };
            let (relay, cache) = (self.relay.clone(), self.cache.clone());
            // Its own task: others may join, so the first caller leaving must
            // not cancel it.
            tokio::spawn(async move {
                let _ = answer.send(load(relay, cache, landing).await);
            });
        }
        joined
    }
}

fn lock(in_flight: &InFlight) -> std::sync::MutexGuard<'_, HashMap<String, Batch>> {
    in_flight.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Clears a batch from the in-flight map however its task ends; a leftover
/// would answer for its pubkeys forever.
struct Landing {
    in_flight: InFlight,
    keys: Vec<String>,
}

impl Drop for Landing {
    fn drop(&mut self) {
        let mut in_flight = lock(&self.in_flight);
        for key in &self.keys {
            in_flight.remove(key);
        }
    }
}

async fn load(
    relay: RelayClient,
    cache: Cache<String, Entry>,
    landing: Landing,
) -> Option<Arc<HashMap<String, Entry>>> {
    let keys = &landing.keys;
    let mut filter = json!({ "authors": keys, "kinds": [0] });
    if keys.len() == 1 {
        filter["limit"] = json!(1);
    }
    let answer = relay
        .read(vec![filter])
        .await
        .map_err(|e| tracing::warn!("kind-0 read for {} pubkeys failed: {e}", keys.len()))
        .ok()?;
    let mut newest = newest_profiles(answer.events);
    let entries: HashMap<String, Entry> = keys
        .iter()
        .map(|key| {
            let entry = Entry {
                meta: newest.remove(key).map(Arc::new),
                unsure: answer.partial,
            };
            (key.clone(), entry)
        })
        .filter(|(_, entry)| entry.meta.is_some() || !entry.unsure)
        .collect();
    // Before `landing` drops, so there is no moment when a profile is in neither.
    for (key, entry) in &entries {
        cache.insert(key.clone(), entry.clone()).await;
    }
    Some(Arc::new(entries))
}

/// The newest readable kind-0 per pubkey.
fn newest_profiles(events: Vec<Value>) -> HashMap<String, ProfileMeta> {
    let mut newest: HashMap<String, (u64, ProfileMeta)> = HashMap::new();
    for e in events
        .into_iter()
        .filter_map(|v| serde_json::from_value::<Event>(v).ok())
        .filter(|e| e.kind == 0)
    {
        let Ok(meta) = ProfileMeta::from_kind0_content(&e.content) else {
            continue;
        };
        let key = e.pubkey.to_lowercase();
        if newest.get(&key).is_none_or(|(at, _)| e.created_at > *at) {
            newest.insert(key, (e.created_at, meta));
        }
    }
    newest.into_iter().map(|(k, (_, meta))| (k, meta)).collect()
}
