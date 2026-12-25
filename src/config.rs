use std::env;

/// Runtime configuration, all from env so the same binary works in compose and k8s.
#[derive(Clone, Debug)]
pub struct Config {
    pub bind_addr: String,
    /// brainstorm-server base (ORE-02 follower counts). No trailing slash.
    pub api_base_url: String,
    /// This environment's canonical origin, no trailing slash. Every absolute
    /// URL we emit comes from here; the request `Host` is never read. CONTEXT.md.
    pub app_base_url: String,
    /// The only relay we query. Config, not an `nprofile` hint. CONTEXT.md.
    pub local_relay_url: String,
    /// Reads open at once on one relay connection. The search relay refuses
    /// past 50 (its NIP-11 `max_subscriptions`).
    pub relay_max_subscriptions: usize,
    /// Relay connections when the first is full. Normally there is one.
    pub relay_max_connections: usize,
    /// How long a kind-0 is reused across cards and note mentions. Short: it
    /// adds to `cache_ttl_secs` before a renamed profile shows. 0 keeps none.
    pub profile_cache_ttl_secs: u64,
    pub card_cache_capacity: u64,
    pub png_cache_max_bytes: u64,
    pub cache_ttl_secs: u64,
    /// Short: the meta HTML is tiny and must pick up a new `?v=` promptly.
    pub html_cache_max_age: u64,
    /// Long: image URLs are content-addressed, so a given one never changes.
    pub image_cache_max_age: u64,
    /// TTL for provisional cards, so they self-correct quickly.
    pub provisional_ttl_secs: u64,
    /// How long an entity or kind-0 the relay doesn't have is remembered as missing.
    /// Short, because a just-posted note may reach the relay seconds later; not
    /// zero, because every page view of a missing note would otherwise pay the
    /// reads and the retry pause again. 0 never remembers it.
    pub not_found_ttl_secs: u64,
    /// The UI's image proxy (imgproxy), as a path under `app_base_url`. An
    /// entity's own picture is advertised through it, resized and as JPEG, so
    /// every previewer can fetch it. Empty advertises the original URL.
    pub img_proxy_path: String,
    pub fetch_timeout_secs: u64,
    /// Pause before re-reading an entity the relay lacked: the first crawler hit often lands seconds after posting.
    pub entity_retry_delay_ms: u64,
    pub avatar_timeout_secs: u64,
    /// Whole-request budget for gathering card data. Crawlers give up at 5-10s.
    pub request_deadline_secs: u64,
    /// Hard cap on an avatar response body, before decode.
    pub avatar_max_bytes: u64,
    /// In-flight renders. Stampede protection coalesces the same pubkey; this
    /// bounds a burst of distinct ones, each of which costs a fetch and a raster.
    ///
    /// Also the memory bound that matters: each render holds a ~3 MB pixmap plus
    /// a decoded avatar (capped at `avatar_max_bytes` on the wire and 32 MB
    /// decoded), so this multiplies against the container limit.
    ///
    /// Re-derived 2026-09-11 against measurements; the old note here read
    /// "8 x 32 MB plus the 64 MB card cache fits 512Mi", which predated both
    /// the link-preview cache and `max_concurrent_previews` and assumed a
    /// runtime floor about four times what it is:
    ///
    ///   8 renders x 32 MB decode ceiling ...... 256 MB  (bound, not typical)
    ///   16 previews x 512 KB body cap .........   8 MB
    ///   cache ceilings (64 png + 16 preview
    ///     + 16 map tiles + 8 profiles) ........ 106 MB
    ///   runtime floor .........................  25 MB
    ///                                    peak  ~ 395 MB of 512Mi
    ///
    /// Fonts (~22 MB) are file-mapped once, shared by resvg and measuring.
    ///
    /// The 32 MB is a decode ceiling reached only by a maximal source image:
    /// eight concurrent renders with no avatar moved measured RSS by nothing.
    /// On the real musl image, 2048² avatars peaked ~250 MB and RSS fell back
    /// to ~80 MB within seconds.
    /// A card PNG measures ~113 KB, so the 64 MB cache holds roughly 590.
    ///
    /// This and `max_concurrent_previews` are independent budgets that can
    /// coincide, so raising either without redoing this sum is how the pod
    /// starts OOMKilling.
    pub max_concurrent_renders: usize,
    /// Salt folded into the `?v=` image hash.
    ///
    /// The hash otherwise covers only the card's INPUTS, so a change to how the
    /// card is *drawn* produces identical URLs and never reaches anything that
    /// already cached one — and those are served immutable for a year. Defaults
    /// to the commit the binary was built from (`GIT_SHA` at build time, set by
    /// CI), so it moves exactly when the renderer can have changed; crate version
    /// for local builds. Set the env var only to force a re-render.
    pub render_epoch: String,
    /// Per-hop timeout for a link-preview fetch. A page that has not answered
    /// in this long is not worth a card.
    pub link_preview_timeout_secs: u64,
    /// Whole-request budget for a link preview, spanning every redirect hop.
    /// Must fit inside `router_timeout_secs`.
    pub link_preview_deadline_secs: u64,
    /// Hard cap on a previewed page body. The metadata lives in `<head>`, so
    /// this is generous rather than tight.
    pub link_preview_max_bytes: u64,
    /// In-flight link-preview fetches. Route-scoped, for the reason
    /// `build_router` gives.
    pub max_concurrent_previews: usize,
    /// How long a parsed preview is held, and the `max-age` the response
    /// advertises — the browser and nginx cache for exactly as long as we do.
    pub link_preview_cache_ttl_secs: u64,
    /// Ceiling on the preview cache, in bytes. Byte-bounded rather than
    /// entry-bounded because entry size varies by an order of magnitude, and
    /// the figure that has to fit the pod's memory limit is bytes.
    pub link_preview_cache_max_bytes: u64,
    /// How long a robots.txt we successfully read stays good for. Only the
    /// first preview per origin pays the round trip.
    pub robots_cache_ttl_secs: u64,
    /// Origins we hold robots.txt for. Small values, so this is bounded by
    /// entries rather than bytes.
    pub robots_cache_capacity: u64,
    /// Shorter than the page timeout: robots.txt is small and sits in front of
    /// the fetch a reader is waiting on, so it must not be able to spend the
    /// whole deadline on its own.
    pub robots_timeout_secs: u64,
    /// Requests per window from traffic our own SPA originated. High enough
    /// that a real user never meets it.
    pub link_preview_rate_trusted: u32,
    /// Requests per window from everything else.
    pub link_preview_rate_untrusted: u32,
    /// The fixed window both rates are counted over.
    pub link_preview_rate_window_secs: u64,
    /// How many entries to count back from the **right** of `X-Forwarded-For`
    /// to find the address our own proxy wrote. Defaults to 2 — client ->
    /// ingress -> the UI's nginx -> here. The leftmost entry is whatever the
    /// client sent, so it is never read.
    pub trusted_proxy_hops: usize,
    /// Test seam, deliberately not configuration. `from_env` pins it false and
    /// no environment variable reaches it, so no deployment can turn the
    /// address guard off; integration tests set it by building `Config`
    /// in-process to reach a loopback stub. Loopback only — every other
    /// reserved range stays refused either way.
    pub allow_loopback_preview_targets: bool,
    /// Directory with the bundled fonts.
    pub assets_dir: String,
    /// Must match a family in `assets_dir`. Not inferred from load order.
    pub font_family: String,
    /// DList items whose `z` is this coordinate get a place card.
    pub place_concept: String,
    /// The tiles server the place map is drawn from, no trailing slash. In-cluster in the chart.
    pub tiles_base_url: String,
    /// Sent as `X-NF-Tiles-Key`. Without it we send our own `Origin`, which is rate-limited.
    pub tiles_key: Option<String>,
    /// Whole budget for a map's tiles.
    pub tiles_timeout_secs: u64,
}

/// The UI's `views.place` (`dictionary.config.json`).
pub const DEFAULT_PLACE_CONCEPT: &str =
    "39998:b83a28b7e4e5d20bd960c5faeb6625f95529166b8bdb045d42634a2f35919450:food-and-drink-places";

/// The commit this binary was built from, or the crate version when built without `GIT_SHA`.
const BUILD_EPOCH: &str = match option_env!("GIT_SHA") {
    Some(sha) if !sha.is_empty() => sha,
    _ => env!("CARGO_PKG_VERSION"),
};

fn var(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

impl Config {
    pub fn from_env() -> Self {
        let app_base_url = var("APP_BASE_URL", "https://brainstorm.world")
            .trim_end_matches('/')
            .to_string();

        Config {
            bind_addr: var("BIND_ADDR", "0.0.0.0:8080"),
            api_base_url: var("API_BASE_URL", "http://brainstorm-server:8000")
                .trim_end_matches('/')
                .to_string(),
            app_base_url,
            local_relay_url: var("LOCAL_RELAY_URL", "wss://search.brainstorm.world"),
            // Clamped: with no slot, no read would ever start.
            relay_max_subscriptions: parse::<usize>("RELAY_MAX_SUBSCRIPTIONS", 40).max(1),
            relay_max_connections: parse::<usize>("RELAY_MAX_CONNECTIONS", 4).max(1),
            profile_cache_ttl_secs: parse("PROFILE_CACHE_TTL_SECS", 60),
            card_cache_capacity: parse("CACHE_MAX_ENTRIES", 500),
            png_cache_max_bytes: parse("CACHE_MAX_BYTES", 64 * 1024 * 1024),
            cache_ttl_secs: parse("CACHE_TTL_SECS", 600),
            html_cache_max_age: parse("HTML_CACHE_MAX_AGE", 300),
            image_cache_max_age: parse("IMAGE_CACHE_MAX_AGE", 31_536_000),
            provisional_ttl_secs: parse("PROVISIONAL_TTL_SECS", 60),
            not_found_ttl_secs: parse("NOT_FOUND_TTL_SECS", 15),
            // Set but empty turns the proxy off, so not `var`, which reads empty as unset.
            img_proxy_path: env::var("IMG_PROXY_PATH")
                .unwrap_or_else(|_| "/img".into())
                .trim_end_matches('/')
                .to_string(),
            fetch_timeout_secs: parse("FETCH_TIMEOUT_SECS", 4),
            entity_retry_delay_ms: parse("ENTITY_RETRY_DELAY_MS", 1500),
            avatar_timeout_secs: parse("AVATAR_TIMEOUT_SECS", 5),
            request_deadline_secs: parse("REQUEST_DEADLINE_SECS", 4),
            avatar_max_bytes: parse("AVATAR_MAX_BYTES", 5 * 1024 * 1024),
            max_concurrent_renders: parse("MAX_CONCURRENT_RENDERS", 8),
            render_epoch: var("RENDER_EPOCH", BUILD_EPOCH),
            link_preview_timeout_secs: parse("LINK_PREVIEW_TIMEOUT_SECS", 3),
            link_preview_deadline_secs: parse("LINK_PREVIEW_DEADLINE_SECS", 5),
            link_preview_max_bytes: parse("LINK_PREVIEW_MAX_BYTES", 512_000),
            max_concurrent_previews: parse("MAX_CONCURRENT_PREVIEWS", 16),
            link_preview_cache_ttl_secs: parse("LINK_PREVIEW_CACHE_TTL_SECS", 86_400),
            link_preview_cache_max_bytes: parse("LINK_PREVIEW_CACHE_MAX_BYTES", 16 * 1024 * 1024),
            robots_cache_ttl_secs: parse("ROBOTS_CACHE_TTL_SECS", 86_400),
            robots_cache_capacity: parse("ROBOTS_CACHE_CAPACITY", 4_096),
            robots_timeout_secs: parse("ROBOTS_TIMEOUT_SECS", 2),
            link_preview_rate_trusted: parse("LINK_PREVIEW_RATE_TRUSTED", 600),
            link_preview_rate_untrusted: parse("LINK_PREVIEW_RATE_UNTRUSTED", 20),
            link_preview_rate_window_secs: parse("LINK_PREVIEW_RATE_WINDOW_SECS", 60),
            // Clamped, not just defaulted: 0 reads nothing and silently drops
            // every caller into the shared peer bucket, which is the bug
            // counting from the right exists to avoid.
            trusted_proxy_hops: parse::<usize>("TRUSTED_PROXY_HOPS", 2).max(1),
            allow_loopback_preview_targets: false,
            assets_dir: var("ASSETS_DIR", "assets"),
            font_family: var("FONT_FAMILY", "Figtree"),
            place_concept: var("PLACE_CONCEPT", DEFAULT_PLACE_CONCEPT),
            tiles_base_url: var(
                "TILES_BASE_URL",
                "https://map-tiles-server.brainstorm.world",
            )
            .trim_end_matches('/')
            .to_string(),
            tiles_key: env::var("TILES_KEY").ok().filter(|s| !s.is_empty()),
            tiles_timeout_secs: parse("TILES_TIMEOUT_SECS", 5),
        }
    }

    /// Whether reserved addresses are refused when previewing a link. Three
    /// things read it: the pre-connect check, the resolver the fetching client
    /// dials through, and `parse` — which judges `og:image` by the same ranges,
    /// so an address we would not dial is not one we hand the browser.
    ///
    /// Here rather than in `link_preview` because `AppState::new` needs it to
    /// build that client, before there is a state to ask.
    pub fn reserved_policy(&self) -> crate::net::Reserved {
        if self.allow_loopback_preview_targets {
            crate::net::Reserved::AllowLoopback
        } else {
            crate::net::Reserved::Refuse
        }
    }

    /// The router's whole-request budget. Card assembly and the avatar fetch
    /// are sequential and separately bounded, so it has to cover both or the
    /// timeout layer 504s a render that was going to succeed.
    ///
    /// Lives here rather than inline in `build_router` so the config tests can
    /// assert other deadlines fit inside it without restating the formula.
    pub fn router_timeout_secs(&self) -> u64 {
        let visual = self.avatar_timeout_secs.max(self.tiles_timeout_secs);
        self.entity_deadline().as_secs_f64().ceil() as u64 + visual + 2
    }

    /// Entity card worst case: read, pause, re-read, then the delete and author reads side by side.
    pub fn entity_deadline(&self) -> std::time::Duration {
        let read = std::time::Duration::from_secs(self.fetch_timeout_secs);
        let follow_up = read.max(std::time::Duration::from_secs(self.request_deadline_secs));
        read * 2 + std::time::Duration::from_millis(self.entity_retry_delay_ms) + follow_up
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_coherent() {
        let c = Config::from_env();
        // The canonical origin must never carry a trailing slash, or every
        // emitted URL gets a double one.
        assert!(!c.app_base_url.ends_with('/'));
        assert!(!c.api_base_url.ends_with('/'));
        assert!(!c.tiles_base_url.ends_with('/'));
        // The HTML must expire long before the image it points at, or a
        // changed `?v=` would never be advertised.
        assert!(c.html_cache_max_age < c.image_cache_max_age);
        // Provisional cards must expire sooner than settled ones.
        assert!(c.provisional_ttl_secs <= c.cache_ttl_secs);
        // The per-call timeout has to fit inside the whole-request budget.
        assert!(c.fetch_timeout_secs <= c.request_deadline_secs);
        // Same for a link preview: per hop inside the request deadline, and
        // that deadline inside the router's, or the 504 comes from the timeout
        // layer with no Cache-Control instead of from the endpoint.
        assert!(c.link_preview_timeout_secs <= c.link_preview_deadline_secs);
        assert!(c.link_preview_deadline_secs < c.router_timeout_secs());
        // Nothing in the environment may relax the address guard.
        assert!(!c.allow_loopback_preview_targets);
        // The two tiers only mean something if one is a ceiling and the other
        // a throttle; equal rates would make the Sec-Fetch-Site check dead code.
        assert!(c.link_preview_rate_untrusted < c.link_preview_rate_trusted);
        assert!(c.link_preview_rate_window_secs > 0);
        // Counting back zero hops reads nothing and silently falls through to
        // the shared peer address, which is the bug this whole scheme exists
        // to avoid.
        assert!(c.trusted_proxy_hops >= 1);
        // robots.txt is fetched before the page and inside the same deadline,
        // so its timeout plus a page hop must still fit.
        assert!(
            c.robots_timeout_secs + c.link_preview_timeout_secs <= c.link_preview_deadline_secs
        );
    }
}
