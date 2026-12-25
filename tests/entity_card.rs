//! `/e/{id}` and `/s/{code}` for events: what a crawler sees for a shared note.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{routing::get, Json, Router};
use brainstorm_og::config::Config;
use brainstorm_og::nip19::{self, Entity};
use common::relay::{event, StubRelay};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const APP: &str = "https://brainstorm.test";
const ALICE: &str = "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d";
const BOB: &str = "82341f882b6eabcd2ba7f1ef90aad961cf074af15b9ef44a09f9d2a8fbfbe6a2";
const NOTE: &str = "b9f5441e45ca39179320e0031cfb18e34078673dcc3d3e3a3b3a981760aa5696";
const OTHER: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn kind0(pubkey: &str, name: &str) -> Value {
    event(
        &format!("{:0>64}", name.len()),
        pubkey,
        0,
        &json!({ "name": name }).to_string(),
        json!([]),
    )
}

fn note(id: &str, content: &str, tags: Value) -> Value {
    event(id, ALICE, 1, content, tags)
}

fn nevent(id: &str) -> String {
    Entity::Event { id: id.into() }.canonical()
}

fn router(relay: &StubRelay, api: Option<String>) -> Router {
    common::router_with(Config {
        app_base_url: APP.into(),
        local_relay_url: relay.url.clone(),
        api_base_url: api.unwrap_or_else(|| "http://127.0.0.1:1".into()),
        ..common::config()
    })
}

async fn get_on(app: &Router, uri: &str) -> (StatusCode, String, String) {
    let res = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let cache = res
        .headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, cache, String::from_utf8_lossy(&bytes).into_owned())
}

fn meta<'a>(body: &'a str, property: &str) -> &'a str {
    let needle = format!(r#"property="{property}" content=""#);
    let start = body
        .find(&needle)
        .unwrap_or_else(|| panic!("no {property}: {body}"))
        + needle.len();
    &body[start..start + body[start..].find('"').unwrap()]
}

#[tokio::test]
async fn a_note_unfurls_with_its_text_and_author() {
    let bob = nip19::npub_from_hex(BOB).unwrap();
    let relay = StubRelay::start(vec![
        note(
            NOTE,
            &format!("gm nostr:{bob} https://x.com/a.png see you"),
            json!([]),
        ),
        kind0(ALICE, "alice"),
        kind0(BOB, "bob"),
    ])
    .await;
    let (status, cache, body) =
        get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(cache, "public, max-age=300");
    assert_eq!(meta(&body, "og:title"), "alice on Brainstorm");
    assert_eq!(meta(&body, "og:description"), "gm @bob see you");
    assert_eq!(meta(&body, "og:type"), "article");
    assert!(body.contains(r#"name="twitter:card" content="summary_large_image""#));
    let canonical = format!("{APP}/e/{}", nevent(NOTE));
    assert!(
        body.contains(&format!(r#"<link rel="canonical" href="{canonical}"/>"#)),
        "{body}"
    );
    assert_eq!(meta(&body, "og:url"), canonical);
    // The note's own picture, not our card: through the image proxy, as a
    // JPEG, and no size we don't know.
    let proxied = format!("{APP}/img/insecure/media_1280/plain/https%3A%2F%2Fx.com%2Fa.png@jpg");
    assert_eq!(meta(&body, "og:image"), proxied);
    assert_eq!(meta(&body, "og:image:type"), "image/jpeg");
    assert!(!body.contains("og:image:width"), "{body}");
    assert!(body.contains(&format!(r#"name="twitter:image" content="{proxied}""#)));
}

#[tokio::test]
async fn without_the_image_proxy_the_original_is_advertised() {
    let relay = StubRelay::start(vec![
        note(NOTE, "look http://x.com/a.png", json!([])),
        kind0(ALICE, "alice"),
    ])
    .await;
    let app = common::router_with(Config {
        app_base_url: APP.into(),
        local_relay_url: relay.url.clone(),
        img_proxy_path: String::new(),
        ..common::config()
    });
    let (status, _, body) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(meta(&body, "og:image"), "http://x.com/a.png");
    assert!(!body.contains("og:image:type"), "{body}");
}

#[tokio::test]
async fn a_note_without_an_image_advertises_its_card() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let (status, _, body) = get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        meta(&body, "og:image").starts_with(&format!("{APP}/og/e/{}.png?v=", nevent(NOTE))),
        "{body}"
    );
    assert_eq!(meta(&body, "og:image:width"), "1200");
    assert_eq!(meta(&body, "og:image:height"), "630");
}

#[tokio::test]
async fn an_image_only_note_unfurls_as_its_image() {
    let relay = StubRelay::start(vec![
        note(NOTE, "https://x.com/a.jpg", json!([])),
        kind0(ALICE, "alice"),
    ])
    .await;
    let app = router(&relay, None);
    let (status, _, body) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(meta(&body, "og:title"), "alice on Brainstorm");
    assert!(
        meta(&body, "og:image").ends_with("https%3A%2F%2Fx.com%2Fa.jpg@jpg"),
        "{body}"
    );
    // No words to describe it with, so no empty description either.
    assert!(!body.contains("description"), "{body}");
}

#[tokio::test]
async fn the_fragment_is_the_tags_alone() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let app = router(&relay, None);
    let (status, _, page) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
    let (f_status, cache, fragment) = get_on(&app, &format!("/meta/e/{}", nevent(NOTE))).await;

    assert_eq!((status, f_status), (StatusCode::OK, StatusCode::OK));
    assert_eq!(cache, "public, max-age=300");
    assert!(
        fragment.starts_with("<meta name=\"description\""),
        "{fragment}"
    );
    for absent in [
        "<!doctype",
        "<html",
        "<head",
        "<title",
        "charset",
        "viewport",
        "<body",
    ] {
        assert!(
            !fragment.to_lowercase().contains(absent),
            "{absent} in {fragment}"
        );
    }
    // Every tag the page has, the fragment has: the page is the fragment, wrapped.
    assert!(
        page.contains(&fragment),
        "page:\n{page}\nfragment:\n{fragment}"
    );
}

#[tokio::test]
async fn fragments_skip_and_refuse_like_their_pages() {
    let relay = StubRelay::start(vec![]).await;
    let app = router(&relay, None);
    let (status, _, body) = get_on(&app, &format!("/meta/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.is_empty(), "{body}");
    let (status, _, body) = get_on(&app, "/meta/e/garbage").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.is_empty(), "{body}");
}

#[tokio::test]
async fn og_accepts_a_note_id_as_well_as_og_e() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let app = router(&relay, None);
    let note1 = nip19::note_from_hex(NOTE).unwrap();
    for id in [nevent(NOTE), note1] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/og/{id}.png"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{id}");
        assert_eq!(res.headers()["content-type"], "image/png");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    }
}

#[tokio::test]
async fn note_ids_and_hinted_nevents_share_the_hint_free_canonical() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let app = router(&relay, None);
    let note1 = nip19::note_from_hex(NOTE).unwrap();
    let (status, _, body) = get_on(&app, &format!("/e/{note1}/")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(meta(&body, "og:url"), format!("{APP}/e/{}", nevent(NOTE)));
}

#[tokio::test]
async fn the_image_is_a_png() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let app = router(&relay, None);
    let res = app
        .oneshot(
            Request::builder()
                .uri(format!("/og/e/{}.png?v=x", nevent(NOTE)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "image/png");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
}

/// The page's `og:image` path, and that image's cache header and bytes.
async fn card_image(app: &Router, page: &str) -> (String, String, Vec<u8>) {
    let (_, _, body) = get_on(app, page).await;
    let url = meta(&body, "og:image").to_string();
    let path = url.strip_prefix(APP).unwrap().to_string();
    let (cache, bytes) = image(app, &path).await;
    (path, cache, bytes)
}

async fn image(app: &Router, path: &str) -> (String, Vec<u8>) {
    let req = Request::builder().uri(path).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cache = res.headers()["cache-control"].to_str().unwrap().to_string();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (cache, bytes.to_vec())
}

#[tokio::test]
async fn only_a_settled_card_under_its_own_hash_is_immutable() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let app = router(&relay, None);
    for page in [format!("/e/{}", nevent(NOTE)), format!("/p/{ALICE}")] {
        let (path, cache, _) = card_image(&app, &page).await;
        assert!(cache.contains("immutable"), "{path}: {cache}");
        let bare = path.split('?').next().unwrap();
        for stale in [bare.to_string(), format!("{bare}?v=old")] {
            assert_eq!(image(&app, &stale).await.0, "public, max-age=5", "{stale}");
        }
    }
}

#[tokio::test]
async fn a_healed_card_is_drawn_again() {
    let mention = format!("hi nostr:{}", nip19::npub_from_hex(BOB).unwrap());
    let relay = StubRelay::start(vec![
        note(NOTE, &mention, json!([])),
        kind0(ALICE, "alice"),
        kind0(BOB, "bob"),
    ])
    .await;
    let app = common::router_with(Config {
        app_base_url: APP.into(),
        local_relay_url: relay.url.clone(),
        provisional_ttl_secs: 1,
        ..common::config()
    });
    relay.refuse_kind(Some(0));
    let pages = [format!("/e/{}", nevent(NOTE)), format!("/p/{BOB}")];
    let mut before = Vec::new();
    for page in &pages {
        let shown = card_image(&app, page).await;
        assert_eq!(shown.1, "public, max-age=1");
        before.push(shown);
    }
    relay.refuse_kind(None);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    for (page, (path, _, bytes)) in pages.iter().zip(before) {
        let (new_path, cache, new_bytes) = card_image(&app, page).await;
        assert_ne!(new_path, path);
        assert!(new_bytes != bytes, "{page} kept its provisional image");
        assert!(cache.contains("immutable"), "{cache}");
    }
}

#[tokio::test]
async fn an_image_missing_its_avatar_is_not_final() {
    let content = json!({ "name": "alice", "picture": "http://127.0.0.1:1/a.png" });
    let profile = event(OTHER, ALICE, 0, &content.to_string(), json!([]));
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), profile]).await;
    let app = router(&relay, None);
    for page in [format!("/e/{}", nevent(NOTE)), format!("/p/{ALICE}")] {
        assert_eq!(card_image(&app, &page).await.1, "public, max-age=5");
    }
}

#[tokio::test]
async fn an_unreadable_note_is_not_reported_as_missing() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let app = router(&relay, None);
    let uri = format!("/e/{}", nevent(NOTE));
    relay.refuse(Some("ids"));
    let (status, cache, _) = get_on(&app, &uri).await;
    assert_eq!((status, &*cache), (StatusCode::NOT_FOUND, "no-store"));
    relay.refuse(None);
    relay.set_partial(Some("ids"));
    let (status, cache, _) = get_on(&app, &uri).await;
    assert_eq!((status, &*cache), (StatusCode::NOT_FOUND, "no-store"));
    relay.set_partial(None);
    assert_eq!(get_on(&app, &uri).await.0, StatusCode::OK);
}

/// A page on a relay whose first partial answer, and only notice, went to
/// another page.
async fn after_an_earlier_partial_answer(
    relay: &StubRelay,
    key: &'static str,
    page: &str,
) -> Router {
    let app = common::router_with(Config {
        app_base_url: APP.into(),
        local_relay_url: relay.url.clone(),
        provisional_ttl_secs: 1,
        ..common::config()
    });
    relay.set_partial(Some("ids"));
    get_on(&app, &format!("/e/{}", nevent(OTHER))).await;
    relay.set_partial(Some(key));
    assert_eq!(get_on(&app, page).await.0, StatusCode::OK);
    relay.set_partial(None);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    app
}

#[tokio::test]
async fn a_partial_delete_check_is_not_taken_for_not_deleted() {
    let relay = StubRelay::start(vec![
        note(NOTE, "hello", json!([])),
        kind0(ALICE, "alice"),
        event(OTHER, ALICE, 5, "", json!([["e", NOTE]])),
    ])
    .await;
    let page = format!("/e/{}", nevent(NOTE));
    let app = after_an_earlier_partial_answer(&relay, "#e", &page).await;
    assert_eq!(relay.connections(), 1);
    assert_eq!(get_on(&app, &page).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn what_a_partial_answer_finds_may_have_a_newer_version() {
    let post = |title: &str, at: u64| {
        let tags = json!([["d", "post"], ["title", title]]);
        let mut e = event(NOTE, ALICE, 30023, "body", tags);
        e["created_at"] = json!(at);
        e
    };
    let relay = StubRelay::start(vec![post("Old", 1), kind0(ALICE, "alice")]).await;
    let id = Entity::Address {
        kind: 30023,
        pubkey: ALICE.into(),
        d: "post".into(),
    };
    let page = format!("/e/{}", id.canonical());
    let app = after_an_earlier_partial_answer(&relay, "none", &page).await;
    relay.push(post("New", 2));
    let (_, _, body) = get_on(&app, &page).await;
    assert!(meta(&body, "og:title").contains("New"), "{body}");
}

#[tokio::test]
async fn an_address_delete_covers_only_versions_up_to_its_date() {
    let address = json!([["a", format!("30023:{ALICE}:post")]]);
    let mut article = event(
        NOTE,
        ALICE,
        30023,
        "body",
        json!([["d", "post"], ["title", "Post"]]),
    );
    let id = Entity::Address {
        kind: 30023,
        pubkey: ALICE.into(),
        d: "post".into(),
    };
    let uri = format!("/e/{}", id.canonical());
    let delete = event(OTHER, ALICE, 5, "", address);
    for (age, status) in [
        (0, StatusCode::NOT_FOUND),
        (1, StatusCode::OK), // published again a second later
    ] {
        article["created_at"] = json!(delete["created_at"].as_u64().unwrap() + age);
        let relay = StubRelay::start(vec![article.clone(), delete.clone()]).await;
        assert_eq!(get_on(&router(&relay, None), &uri).await.0, status);
    }
}

#[tokio::test]
async fn a_missing_note_is_retried_once_then_skipped_briefly() {
    let relay = StubRelay::start(vec![]).await;
    let app = router(&relay, None);
    let (status, cache, body) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(cache, "public, max-age=60");
    assert!(!body.contains("og:title"));
    assert_eq!(
        relay.filters_with("ids").len(),
        2,
        "expected exactly one retry"
    );

    // Not cached here: once it reaches the relay, the next hit gets a card.
    relay.push(note(NOTE, "hello", json!([])));
    let (status, _, _) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_missing_note_is_remembered_briefly_when_configured() {
    let relay = StubRelay::start(vec![]).await;
    let app = common::router_with(Config {
        app_base_url: APP.into(),
        local_relay_url: relay.url.clone(),
        not_found_ttl_secs: 30,
        ..common::config()
    });
    for _ in 0..3 {
        let (status, _, _) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    // One read and its retry, then the answer is remembered.
    assert_eq!(relay.filters_with("ids").len(), 2);
}

#[tokio::test]
async fn a_load_the_caller_gives_up_on_still_lands_in_the_cache() {
    // As nginx does when the include runs past its timeout.
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    relay.stall("ids", 1); // the first read times out (1 s), the retry lands
    let state = brainstorm_og::state::AppState::new(Config {
        app_base_url: APP.into(),
        local_relay_url: relay.url.clone(),
        ..common::config()
    })
    .unwrap();
    let app = brainstorm_og::build_router(state.clone());
    let request = app.clone().oneshot(
        Request::builder()
            .uri(format!("/meta/e/{}", nevent(NOTE)))
            .body(Body::empty())
            .unwrap(),
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), request)
            .await
            .is_err(),
        "the stalled read should outlast the caller"
    );
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let key = Entity::Event { id: NOTE.into() }.key();
    assert!(
        matches!(state.entity_cache.get(&key).await, Some(Ok(_))),
        "the abandoned load was cancelled instead of cached"
    );
    let (status, _, _) = get_on(&app, &format!("/meta/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(relay.filters_with("ids").len(), 2, "served from the cache");
}

#[tokio::test]
async fn the_delete_check_is_one_read() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;
    let kind5 = relay
        .filters
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["kinds"] == json!([5]))
        .count();
    assert_eq!(kind5, 1);
}

#[tokio::test]
async fn pages_share_one_connection_and_the_profiles_they_name() {
    let mention = format!("hi nostr:{}", nip19::npub_from_hex(BOB).unwrap());
    let relay = StubRelay::start(vec![
        note(NOTE, &mention, json!([])),
        note(OTHER, &mention, json!([])),
        kind0(ALICE, "alice"),
        kind0(BOB, "bob"),
    ])
    .await;
    let app = router(&relay, None);
    let (one, two) = (
        format!("/e/{}", nevent(NOTE)),
        format!("/e/{}", nevent(OTHER)),
    );
    let ((_, _, one), (_, _, two)) = tokio::join!(get_on(&app, &one), get_on(&app, &two));
    for body in [one, two] {
        assert_eq!(meta(&body, "og:title"), "alice on Brainstorm");
        assert!(meta(&body, "og:description").contains("bob"), "{body}");
    }
    get_on(&app, &format!("/p/{BOB}")).await;

    assert_eq!(relay.connections(), 1);
    let kind0_reads = relay.filters_with("authors");
    let kind0_reads = kind0_reads.iter().filter(|f| f["kinds"] == json!([0]));
    assert_eq!(kind0_reads.count(), 2, "alice once, bob once");
}

#[tokio::test]
async fn a_failed_names_read_caches_the_card_briefly() {
    let mention = format!("hi nostr:{}", nip19::npub_from_hex(BOB).unwrap());
    let relay = StubRelay::start(vec![
        note(NOTE, &mention, json!([])),
        kind0(ALICE, "alice"),
        kind0(BOB, "bob"),
    ])
    .await;
    let app = common::router_with(Config {
        local_relay_url: relay.url.clone(),
        provisional_ttl_secs: 1,
        ..common::config()
    });
    // The author is known already, so only the mention's read is refused.
    get_on(&app, &format!("/p/{ALICE}")).await;
    // By kind: a refused delete check would make the card brief by itself.
    relay.refuse_kind(Some(0));
    let uri = format!("/meta/e/{}", nevent(NOTE));
    let (_, _, body) = get_on(&app, &uri).await;
    assert!(meta(&body, "og:description").contains("npub1"), "{body}");
    relay.refuse_kind(None);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let (_, _, body) = get_on(&app, &uri).await;
    assert!(meta(&body, "og:description").contains("bob"), "{body}");
}

#[tokio::test]
async fn a_new_profile_is_not_hidden_by_an_earlier_mention() {
    // Mentioned while it had no kind-0, then published and visited.
    let mention = format!("hi nostr:{}", nip19::npub_from_hex(BOB).unwrap());
    let relay =
        StubRelay::start(vec![note(NOTE, &mention, json!([])), kind0(ALICE, "alice")]).await;
    let app = common::router_with(Config {
        local_relay_url: relay.url.clone(),
        provisional_ttl_secs: 60,
        not_found_ttl_secs: 1,
        ..common::config()
    });
    get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
    relay.push(kind0(BOB, "bob"));
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let (_, _, body) = get_on(&app, &format!("/p/{BOB}")).await;
    assert!(meta(&body, "og:title").contains("bob"), "{body}");
}

#[tokio::test]
async fn a_refused_delete_check_is_not_taken_for_not_deleted() {
    let relay = StubRelay::start(vec![
        note(NOTE, "hello", json!([])),
        kind0(ALICE, "alice"),
        event(OTHER, ALICE, 5, "", json!([["e", NOTE]])),
    ])
    .await;
    relay.refuse(Some("#e"));
    let app = common::router_with(Config {
        local_relay_url: relay.url.clone(),
        provisional_ttl_secs: 1,
        ..common::config()
    });
    let uri = format!("/e/{}", nevent(NOTE));
    assert_eq!(get_on(&app, &uri).await.0, StatusCode::OK);
    relay.refuse(None);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert_eq!(get_on(&app, &uri).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_slow_first_read_and_slow_delete_check_still_draw_the_card() {
    // Worst case: the first read times out, the retry lands, the delete read times out.
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    relay.stall("ids", 1);
    relay.stall("#e", 1);
    let (status, _, body) = get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn reads_name_the_spam_lens() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([]))]).await;
    get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;
    let filters = relay.filters.lock().unwrap().clone();
    assert!(!filters.is_empty());
    for f in filters {
        assert_eq!(f["search"], "include:spam", "{f}");
    }
}

async fn assert_skipped_and_cached(relay: StubRelay, id: &str) {
    let app = router(&relay, None);
    let (status, cache, body) = get_on(&app, &format!("/e/{}", nevent(id))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        cache,
        "public, max-age=60".replace("60", &common::config().cache_ttl_secs.to_string())
    );
    assert!(!body.contains("og:title"));
}

#[tokio::test]
async fn nsfw_notes_are_skipped() {
    for tags in [
        json!([["content-warning", "spoilers"]]),
        json!([["t", "nsfw"]]),
    ] {
        let relay = StubRelay::start(vec![note(NOTE, "hello", tags), kind0(ALICE, "alice")]).await;
        assert_skipped_and_cached(relay, NOTE).await;
    }
}

#[tokio::test]
async fn notes_deleted_by_their_author_are_skipped() {
    let relay = StubRelay::start(vec![
        note(NOTE, "hello", json!([])),
        kind0(ALICE, "alice"),
        event(OTHER, ALICE, 5, "", json!([["e", NOTE]])),
    ])
    .await;
    assert_skipped_and_cached(relay, NOTE).await;
}

#[tokio::test]
async fn a_delete_by_someone_else_does_not_count() {
    let relay = StubRelay::start(vec![
        note(NOTE, "hello", json!([])),
        kind0(ALICE, "alice"),
        event(OTHER, BOB, 5, "", json!([["e", NOTE]])),
    ])
    .await;
    let (status, _, _) = get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_failed_delete_check_caches_the_card_briefly() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    relay.stall("#e", u32::MAX);
    let app = common::router_with(Config {
        local_relay_url: relay.url.clone(),
        provisional_ttl_secs: 1,
        ..common::config()
    });
    let (status, _, _) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unknown delete state still draws"
    );

    relay.stall("#e", 0);
    relay.push(event(OTHER, ALICE, 5, "", json!([["e", NOTE]])));
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let (status, _, _) = get_on(&app, &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "cached past the provisional TTL"
    );
}

#[tokio::test]
async fn video_only_and_bare_quotes_are_skipped() {
    let quote = format!("nostr:{}", nevent(OTHER));
    for content in ["https://x.com/a.mp4", quote.as_str()] {
        let relay =
            StubRelay::start(vec![note(NOTE, content, json!([])), kind0(ALICE, "alice")]).await;
        assert_skipped_and_cached(relay, NOTE).await;
    }
}

#[tokio::test]
async fn unsupported_kinds_are_skipped() {
    let relay = StubRelay::start(vec![
        event(NOTE, ALICE, 7, "+", json!([])),
        kind0(ALICE, "alice"),
    ])
    .await;
    assert_skipped_and_cached(relay, NOTE).await;
}

#[tokio::test]
async fn an_author_without_kind0_gets_a_provisional_card() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([]))]).await;
    let (status, _, body) = get_on(&router(&relay, None), &format!("/e/{}", nevent(NOTE))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(meta(&body, "og:title").starts_with("npub1"), "{body}");
}

#[tokio::test]
async fn bad_ids_are_400() {
    let relay = StubRelay::start(vec![]).await;
    let npub = nip19::npub_from_hex(ALICE).unwrap();
    for id in ["garbage", npub.as_str()] {
        let (status, _, _) = get_on(&router(&relay, None), &format!("/e/{id}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
    }
}

async fn stub_codes() -> String {
    let app = Router::new().route(
        "/shorturl/{code}",
        get(
            |axum::extract::Path(code): axum::extract::Path<String>| async move {
                let (kind, key) = match code.as_str() {
                    "EVENT" => ("event", NOTE.to_string()),
                    "ADDR" => ("address", format!("30023:{ALICE}:my:article")),
                    "HASH" => ("hashtag", "nostr".to_string()),
                    "TAG" => ("tag", format!("{ALICE}:slug")),
                    _ => return Err(StatusCode::NOT_FOUND),
                };
                Ok(Json(
                    json!({ "data": { "kind": kind, "key": key, "relays": [], "path": "/x" } }),
                ))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn an_event_code_renders_the_note_card() {
    let relay = StubRelay::start(vec![note(NOTE, "hello", json!([])), kind0(ALICE, "alice")]).await;
    let (status, _, body) = get_on(&router(&relay, Some(stub_codes().await)), "/s/EVENT").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(meta(&body, "og:url"), format!("{APP}/e/{}", nevent(NOTE)));
}

#[tokio::test]
async fn an_address_code_reads_by_coordinate() {
    let relay = StubRelay::start(vec![]).await;
    let (status, _, _) = get_on(&router(&relay, Some(stub_codes().await)), "/s/ADDR").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let reads = relay.filters_with("#d");
    assert!(!reads.is_empty(), "no coordinate read");
    assert_eq!(reads[0]["#d"], json!(["my:article"]));
    assert_eq!(reads[0]["authors"], json!([ALICE]));
    assert_eq!(reads[0]["kinds"], json!([30023]));
}

#[tokio::test]
async fn hashtag_and_tag_codes_stay_404() {
    let relay = StubRelay::start(vec![]).await;
    let app = router(&relay, Some(stub_codes().await));
    for code in ["HASH", "TAG"] {
        let (status, _, body) = get_on(&app, &format!("/s/{code}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{code}");
        assert!(!body.contains("og:title"));
    }
    assert!(relay.filters.lock().unwrap().is_empty());
}
