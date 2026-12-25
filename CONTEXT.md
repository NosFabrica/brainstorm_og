# brainstorm-og

Renders the share card and the preview meta tags for `/p/{id}`, `/e/{id}`
and the short share links `/s/{code}` resolve to. Replaces
`Brainstorm-UI`'s `useShareMeta.ts`, a client-side stopgap invisible to crawlers.

Also serves **link previews**: reading someone else's page for a link posted in
a note, so the UI can show its title and image. Opposite direction, same
service.

## Language

**Share card**: the rendered 1200×630 image, one term for every kind. Qualify
by entity: profile card, note card, article card, calendar event card, place
card. _Avoid_: OG card, preview image, live preview, entity card — and not
"link preview", which is a different thing below. "OG" survives only in
protocol names (`og:image`, `/og/`).

**Unfurl**: what a third-party crawler does with *our* share link. Inbound only.
_Avoid_: preview, embed.

**Link preview**: what *we* fetch for a third-party URL found in a note — title,
description, image, site name, read from that page's Open Graph tags. The
inverse of an unfurl. Served at `/link-preview`. _Avoid_: unfurl (wrong
direction), card (that's the share card).

**Provisional card**: one the relay may yet correct: assembled without a kind-0,
with mentioned names or the delete check unread, or from a partial answer that
may lack a newer version. Short TTL so it
self-corrects rather than pinning a name-less card.

**Skipped card**: no card is drawn for an entity (not found, nothing to draw,
NSFW, deleted by its author, unsupported kind); the route is a 404 and the
page keeps the SPA's generic tags. Counterpart of the provisional card.

**Short link / code**: `/s/{code}`, where the code stands in for an entity
(`kind` + `key`, e.g. a profile's pubkey). `profile`, `event` and `address`
codes get a card when the entity's kind is supported and it isn't skipped;
`hashtag` and `tag` codes are 404. Say "code" for the identifier and "short link" for the URL — not
"short url", which reads as either. Minted by `brainstorm_server`; immutable
once minted, which is why resolution is cached without a TTL.

## Decisions

### The card publishes no score

No coin, no tier, no number — on the card or in the meta description. An unfurl
lands in front of someone with no stated point of view, no explainer and no
recourse, and it is auto-generated for any pubkey anyone chooses to paste. The
score stays in-app where all three of those exist.

This also removed the `flagged` question entirely. Previously the card clamped
to the unverified floor so a reported account never rendered red; now there is
nothing to clamp.

The server is still asked for the follower and following counts, for the meta
description of a profile without a bio, and nothing else. They come from ORE-02
`POST /stats/pubkey`, not `/user/{hex}/overview`: the latter also works out the
viewer-facing flagged fields, walking every edge the profile has on every call,
which on production took 22–25 s for a large account against ORE-02's 0.5 s.
The rank ORE-02 returns is ignored.

### Metadata comes from the search relay

One relay, from config — not the original six-relay public fan-out,
which is what produced a ~12s worst case, and not `nprofile` hints, which are
attacker-supplied addresses. Hints are parsed (the TLV walk must step over them)
and discarded.

That relay is the shared search relay (`wss://search.brainstorm.world`), not
in-cluster neofry or strfry: kind 0 is no longer synced into them. It refuses
a read that names no lens, so the REQ carries `"search": "include:spam"`: plain
recall, no ranking, nothing filtered. strfry rejects a `search` key outright,
so the relay URL can't point back at it. A cache miss is a cross-cluster round
trip; the fetch timeout and fallback card still apply.

### Relay reads share connections

Each read used to dial, ask and hang up: a note took up to four connections, two
of them in sequence. Measured against the search relay (2026-12-25), dialling
took ~290 ms and the read itself ~100 ms, while 20 subscriptions at once on one
socket all finished within 107 ms. So one task owns one socket and every read is
a subscription on it.

The relay caps subscriptions per connection (50; we use 40). With a relay
answering in 1 s, one socket finished 120 of 400 concurrent reads before they
timed out. So a read that finds every connection full opens another, with no
limit on how many, and the extra ones close once idle. A failed dial answers new
reads for 1 s, so an unreachable relay is not dialled once per read.

Every read of a connection waits on its dial, so one still silent after a
quarter of `FETCH_TIMEOUT_SECS` (1 s by default) is raced by a second.

Reads are not merged into shared REQs: separate subscriptions were as fast, and
merging would tie one read's limit and failure to another's. The exception is
kind 0, which is what pages really have in common — many notes name the same few
people — so profiles are cached and coalesced by pubkey (`src/profiles.rs`).
Entities and their delete checks have no such cache: `entity_cache` already
holds the finished card and coalesces its load.

`CLOSED` and a lost connection are errors. They used to end a read as if it were
complete, so a refused delete check read as "not deleted" and the card of a
deleted note was cached for the full TTL.

The relay also answers from a partly unreachable index, with a `partial:` NOTICE
before the EOSE. It names no subscription and is sent once per connection per
ten minutes (`PartialNotice.kt` in vespa-relay), so on a kept connection only
the first such read is announced. One notice therefore marks every read on every
connection partial for ten minutes: what is absent is unknown, and an
addressable event or kind-0 that is found may have a newer version. After the
relay recovers this over-marks for a while, which costs only short TTLs.

A socket can die silently, and with only one that would stall every page. So a
read sends a ping along, and redials within its own timeout if nothing at all
comes back.

### The request `Host` header is never read

Every absolute URL is built from `APP_BASE_URL`. Trusting `Host`/`X-Forwarded-Host`
let a forged header put an attacker's origin into `og:image`. Config beats an
allowlist: there is no header to validate if we never read one. It also means a
crawler arriving on a legacy alias still consolidates onto the canonical domain.
`prod-values.yaml` lists `brainstorm.nosfabrica.com` first for historical
reasons, but `brainstorm.world` is canonical — so this is set explicitly, not
inferred from list order.

### An event's own picture beats our card

A note that carries a photo, an article with a cover: the preview shows that
picture, as the app does, rather than our drawing of the text. Our card is for
events that have none.

It is advertised through the UI's imgproxy, the one the app already draws
pictures with, not as the author's URL: an original can be megabytes (WhatsApp
drops an `og:image` past ~600 KB), AVIF or WebP (not every previewer decodes
them), or `http://`. The proxied copy is a JPEG at most 1280 wide on our https
origin. We still don't fetch it here; if the proxy is down, nginx redirects a
previewer to the original.

### Image URLs are content-addressed, plus a render epoch

`og:image` carries `?v={hash}` over exactly what the card draws — name, picture,
nip05 — and nothing else. Counts and scores are excluded on purpose: they move
constantly and are not drawn, so hashing them would mint a new URL for a
byte-identical image on every GrapeRank run.

The hash also folds in `RENDER_EPOCH`, because a hash over inputs cannot express
"the renderer changed". Without it a visual fix produces identical URLs and
never reaches anything already holding one — and those are served immutable for
a year. This bit us twice in one day: an avatar fix and the coin removal both
left cached cards stale. It defaults to the git commit the image was built from
(CI passes `GIT_SHA`), so it moves exactly when the renderer can have changed and
stays put across deploys that don't touch this image. The chart used to set it
from the Helm release revision, which restarted the pod on every upgrade.

`immutable` is only for the current hash of a card with nothing missing, and
PNGs are cached by version. An image drawn while the relay or an avatar host was
down used to be served as immutable, and kept under the healed card's new URL
too, so a crawler could hold the wrong picture for a year.

Whatever the tagline eventually becomes, it must be **stable for a given card**
or it desyncs from the hash.

Limits: only helps crawlers that re-fetch the page, and `?v=` must become a path
segment if a CDN that strips query strings is ever put in front.

### Fonts are vendored and fatal if missing

`assets/` ships Figtree, Noto Color Emoji (CBDT) and Noto Sans JP; the runtime
image is `scratch` and has no system fonts. Startup fails if the directory
yields no faces or `FONT_FAMILY` is absent. The old `load_system_fonts()`
fallback meant a bad build stayed *alive* while rendering every card with no
text at all. Verified before committing the ~19 MB: usvg emits CBDT glyphs as
image nodes and resvg decodes them via tiny-skia, and fallback across the three
families is automatic. Hangul is not covered; those names hit the
strip-unrenderable backstop and trim cleanly rather than showing boxes.

### `panic = "abort"` is off

This process decodes attacker-supplied images and rasterises
attacker-influenced text. A panic must fail one request via `CatchPanicLayer`,
not restart the pod and drop every in-flight crawler with it.

### Every visitor gets the tags; nginx includes them

The UI's nginx serves its SPA page on `/p/`, `/e/` and `/s/` to every request
and pastes this service's `/meta/` fragment into its `<head>` with SSI, the
generic tags in `index.html` being the fallback. It used to send only
User-Agents on a list here and the SPA to the rest; a previewer not on the list
— a Signal-style UA, for one — got the generic card even for a profile, and
which UAs Signal and iMessage really send isn't something we can know ahead of
time. With the tags in every page there is no list to keep.

What it costs: a person's page load now waits on the include. Bounded at 5 s in
nginx (over the 4 s profile deadline, so our partial answer wins the race), a
cached card in about a millisecond. So nothing is waited for that won't be
shown: counts only for a profile page without a bio, never for an author
strip; a missing note is remembered for a few seconds rather than re-read on
every view; and a load nginx stopped waiting for finishes in its own task and
is cached for the next visitor instead of being cancelled. The fragment
carries no `<title>`: that names a person's tab, and the app's share screens
restore the title they found on unmount.

Why SSI and not this service serving the page: the SPA's `index.html` belongs to
the UI image and changes with every deploy; nginx already has it. Whatever the
subrequest outputs lands in `<head>` verbatim, nginx's own error pages
included, so every error is turned into an empty 204 there and only an empty
include uses the fallback.

### The include lives in the UI pod's nginx

Not the shared F5 ingress. Staging and prod are the same cluster
(`deploy_targets.conf`), so config in the controller carries prod blast
radius, and `setup_ingress.sh` calls itself the single source of truth for that
config, so anything added out-of-band is dropped on its next run. The UI-nginx
failure mode is reproducible with nginx and `curl` before anything ships.

Consequence worth stating: `ogPreview.enabled` and a UI image carrying the
nginx config are independent halves. Either alone is safe — an unrouted service
idles, an unresolvable upstream leaves the generic tags — but both are needed
for unfurls to work and **neither reports the other missing**, because "og is
absent" and "og is misconfigured" are the same observable.

### The link-preview client filters addresses at DNS resolution

Not only before the connection. A pre-connect check leaves a window in which
the name re-answers with an internal address, and the socket opens on the one
nobody judged. The fetching client resolves through `net::resolver`, which
applies the same address policy to the resolver's answer — and that answer is
what the connector dials, so there is no second, unchecked resolution.

The pre-connect `validate_and_resolve` stays. It is what turns a refused URL
into a 400 the caller can cache, and it judges IP-literal hosts, which never
reach the resolver at all — the connector parses those itself.

A whole answer is rejected when any address in it is reserved, rather than
trimmed to the survivors. A name handing back one internal address is not one
we want to reach at its other one, and it keeps the two checks agreeing.

### Link previews are fetched here, not by `brainstorm_server`

The service that dials attacker-supplied URLs is the one with no database
credentials: a `scratch` image, read-only root, non-root, dropped capabilities.
It also already had the address guard, the hand-followed redirects and the
streaming caps. Putting it in the main API would have meant building all of
that next to Neo4j, Postgres and Redis credentials.

Not taken: reading previews from the note itself. NIP-92 `imeta` could carry
Open Graph fields so no one fetches anything (nips PR #1674), but it has been
dormant since March 2025 and almost no notes carry it.

### The map is drawn here from vector tiles

The place card's map is rasterised by this service: the z14 vector tiles under
the panel, fetched from the cluster's tiles server, drawn with tiny-skia in
Positron's colours at zoom 15 with our pin on top. The tiles server serves
vectors only, and the alternative, a raster sidecar (tileserver-gl,
maplibre-native), is a heavy GL image and another service to run for one
panel per card.

What that costs is labels: no glyph placement, so no street or place names on
the map. The address is printed beside it, which is what a reader needs.

The tiles come through their own client with the server key
(`X-NF-Tiles-Key`), never the link-preview client: the tiles server is ours and
in-cluster, and the preview client's address guard must keep refusing cluster
addresses. A tile that fails, or coordinates that aren't valid, give a card
without the map rather than no card.

### We identify honestly and never impersonate

`BrainstormBot/1.0 (+https://brainstorm.world/bot)`, always. Some sites serve
metadata only to known preview bots: on 2026-09-04 reddit returned ~870 KB with
`og:title` to `Twitterbot/1.0` and an 8 KB shell to an honest bot UA —
Mastodon's real one included. Spoofing would "fix" that. Don't: it is lying
about who we are, and it isn't even reliably better — `Twitterbot/1.0` was
refused by cnn.com and timed out on geyser.fund, both of which served us fine.
Measured cost of honesty: 4 of 56 sites.

### We honour robots.txt, and back off when asked

This reversed. It first took Slack's position — a preview a person triggers is
not crawling, so robots exclusion doesn't apply — and that argument still holds
on its own terms. Two things outweighed it: Cloudflare's Verified Bots
programme requires compliance and is the only fix for Cloudflare-fronted sites
as a class (Medium 403s every user-agent, browsers included), and the choice is
one-way — complying can be relaxed later, being caught ignoring it can't be
undone. Measured cost: nothing in the Nostr sample, mostly X in the mainstream
one. X also disallows its own `/oembed`, so the "use the sanctioned API"
escape doesn't exist.

RFC 9309 rules, token `BrainstormBot`. `Crawl-delay` is ignored: not in the
RFC, and 15–30s values are unworkable for a fetch someone is waiting on. A
robots.txt that can't be read blanks the host for 60s, after one retry on a
refused or reset connection only — never on timeouts or 5xx.

A host that answers 429 or 503, on robots.txt or a page, pauses every fetch to
that host for its `Retry-After`, held to 60s–10 min. A feed full of one site's
links would otherwise keep hitting a site that asked us to stop, which is how a
preview bot gets blocked.

## Accepted risk

Avatar-URL validation is in-process and **pre-connect only**, so DNS rebinding
between check and socket is unmitigated on that path. The cluster runs flannel,
which does not implement NetworkPolicy — an egress policy would apply cleanly
and enforce nothing, which is worse than none. Accepted because the fetched
body is decoded and never echoed: blind SSRF at worst, no exfiltration path.

That reasoning does **not** extend to `/link-preview`, which echoes parsed
content back to the caller and so would turn the same window into a read
primitive. It is closed there by the resolver above rather than accepted.
Giving `avatar_http` the same resolver is worth doing and deliberately has not
been done yet; until it is, the note above is the whole of the argument.
