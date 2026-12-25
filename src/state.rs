use anyhow::{bail, Context};
use bytes::Bytes;
use moka::future::Cache;
use resvg::usvg::fontdb;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::data::Card;

/// Shared, cheaply-cloneable application state.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// Trusted destinations (brainstorm-server's ORE-02). Follows redirects.
    pub http: reqwest::Client,
    /// Attacker-controlled image URLs (avatars, card images). No redirects: one
    /// would bypass the pre-connect address check. Its resolver refuses reserved
    /// addresses at dial time, so a name can't rebind between check and connect.
    pub avatar_http: reqwest::Client,
    /// Third-party pages named in notes. Same no-redirect reasoning and resolver
    /// as `avatar_http`, plus an honest bot identity we never disguise.
    pub preview_http: reqwest::Client,
    /// The tiles server only: ours, from config, so redirects are refused and nothing else is dialled.
    pub tiles_http: reqwest::Client,
    /// Raw tile bodies as served (gzip). A tile changes only with the monthly build.
    pub tile_cache: Cache<crate::map::TileId, Bytes>,
    pub fontdb: Arc<fontdb::Database>,
    /// Bundled faces, for measuring text before layout.
    pub metrics: Arc<crate::render::Metrics>,
    /// Every relay read, over shared connections.
    pub relay: crate::relay::RelayClient,
    /// Kind-0 profiles, shared by cards and the names in note text.
    pub profiles: crate::profiles::Profiles,
    pub card_cache: Cache<String, Card>,
    /// Pubkey -> follower counts, `None` when the fetch failed. Apart from the
    /// card because only a profile page without a bio uses them.
    pub overview_cache: Cache<String, Option<crate::data::Overview>>,
    /// Entity key -> card or skip. Not-found only for `not_found_ttl_secs`.
    pub entity_cache: Cache<String, crate::cards::Outcome>,
    /// Short code -> what it names. Immutable once minted, so no TTL.
    pub short_code_cache: Cache<String, crate::data::ShortTarget>,
    /// Entity key or pubkey, and card version -> PNG.
    pub png_cache: Cache<String, crate::render::Png>,
    /// Fixed-window rate-limit counters for `/link-preview`, keyed by caller and
    /// client IP. Entries expire with the window.
    pub preview_rate: Cache<String, Arc<AtomicU64>>,
    /// Parsed previews, keyed by normalised URL.
    pub link_preview_cache: crate::link_preview::cache::PreviewCache,
    /// robots.txt per origin. Keyed on origin, not URL: the file governs the
    /// whole host, and only the first preview per host should pay for it.
    pub robots_cache: crate::link_preview::robots::RobotsCache,
    /// Hosts that answered 429/503, until their `Retry-After` runs out. Shares
    /// the robots.txt capacity: both are one entry per origin.
    pub host_backoff: crate::link_preview::backoff::BackoffCache,
}

impl AppState {
    pub fn new(config: Config) -> anyhow::Result<Self> {
        let mut db = fontdb::Database::new();
        crate::render::load_fonts(&mut db, &config.assets_dir);

        // No `load_system_fonts()` fallback on purpose — it kept a fontless
        // build alive, rendering every card blank. CONTEXT.md.
        if db.faces().next().is_none() {
            bail!(
                "no fonts found in {} — the image must bundle them (see assets/README.md)",
                config.assets_dir
            );
        }

        let has_family = db.faces().any(|f| {
            f.families
                .iter()
                .any(|(name, _)| name == &config.font_family)
        });
        if !has_family {
            let available: Vec<_> = db
                .faces()
                .filter_map(|f| f.families.first().map(|(n, _)| n.clone()))
                .collect();
            bail!(
                "FONT_FAMILY {:?} not present in {} (found: {:?})",
                config.font_family,
                config.assets_dir,
                available
            );
        }
        let metrics = crate::render::Metrics::load(&mut db, &config.font_family)
            .context("loading font metrics")?;
        tracing::info!(
            font_family = %config.font_family,
            faces = db.len(),
            "fonts loaded"
        );

        let http = reqwest::Client::builder()
            .user_agent("brainstorm-og/0.1")
            .build()
            .context("building http client")?;
        let avatar_http = reqwest::Client::builder()
            .user_agent("brainstorm-og/0.1")
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(crate::net::resolver::system(config.reserved_policy()))
            .build()
            .context("building avatar client")?;

        let preview_http = reqwest::Client::builder()
            .user_agent(crate::link_preview::USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(crate::net::resolver::system(config.reserved_policy()))
            .build()
            .context("building link preview client")?;

        let tiles_http = reqwest::Client::builder()
            .user_agent("brainstorm-og/0.1")
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building tiles client")?;
        let tile_cache = crate::map::tile_cache();

        let relay = crate::relay::RelayClient::new(
            config.local_relay_url.clone(),
            crate::relay::RelayOptions::new(
                Duration::from_secs(config.fetch_timeout_secs),
                config.relay_max_subscriptions,
            ),
        );
        let profiles = crate::profiles::Profiles::new(
            relay.clone(),
            Duration::from_secs(config.profile_cache_ttl_secs),
            Duration::from_secs(config.not_found_ttl_secs),
        );

        let ttl = Duration::from_secs(config.cache_ttl_secs);
        let card_cache = Cache::builder()
            .max_capacity(config.card_cache_capacity)
            // Provisional cards expire sooner; see CardExpiry.
            .expire_after(crate::data::CardExpiry {
                provisional: Duration::from_secs(config.provisional_ttl_secs),
                normal: ttl,
            })
            .build();
        let overview_cache = Cache::builder()
            .max_capacity(config.card_cache_capacity)
            .expire_after(crate::data::OverviewExpiry {
                missing: Duration::from_secs(config.provisional_ttl_secs),
                normal: ttl,
            })
            .build();
        let entity_cache = Cache::builder()
            .max_capacity(config.card_cache_capacity)
            .expire_after(crate::cards::OutcomeExpiry {
                provisional: Duration::from_secs(config.provisional_ttl_secs),
                not_found: Duration::from_secs(config.not_found_ttl_secs),
                normal: ttl,
            })
            .build();
        // Shares CACHE_MAX_ENTRIES with the card cache: both are per-profile in
        // practice, and a second knob for a map of two short strings would be
        // more configuration than it is worth.
        let short_code_cache = Cache::builder()
            .max_capacity(config.card_cache_capacity)
            .build();
        let png_cache = Cache::builder()
            .weigher(|_k: &String, v: &crate::render::Png| {
                v.bytes.len().min(u32::MAX as usize) as u32
            })
            .max_capacity(config.png_cache_max_bytes)
            .expire_after(crate::render::PngExpiry {
                incomplete: Duration::from_secs(config.provisional_ttl_secs),
                normal: ttl,
            })
            .build();

        let preview_rate = crate::link_preview::rate_limit::buckets(Duration::from_secs(
            config.link_preview_rate_window_secs,
        ));
        let link_preview_cache = crate::link_preview::cache::store(
            config.link_preview_cache_max_bytes,
            Duration::from_secs(config.link_preview_cache_ttl_secs),
        );
        let robots_cache = crate::link_preview::robots::store(
            config.robots_cache_capacity,
            Duration::from_secs(config.robots_cache_ttl_secs),
        );
        let host_backoff = crate::link_preview::backoff::store(config.robots_cache_capacity);

        Ok(Self {
            config: Arc::new(config),
            http,
            avatar_http,
            preview_http,
            tiles_http,
            tile_cache,
            fontdb: Arc::new(db),
            metrics: Arc::new(metrics),
            relay,
            profiles,
            card_cache,
            overview_cache,
            entity_cache,
            short_code_cache,
            png_cache,
            preview_rate,
            link_preview_cache,
            robots_cache,
            host_backoff,
        })
    }
}
