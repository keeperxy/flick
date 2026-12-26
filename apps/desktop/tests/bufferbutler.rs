//! Integration tests for Flick's BufferButler loopback playback bridge.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{any, post};
use axum::{Json, Router};
use flick::bufferbutler::{
    BufferButlerClient, ChapterInfo, EofDecision, PlaybackState, QueuedEpisode, SkipKind,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type ReplyFn = Box<dyn Fn(&Value) -> (Duration, Value) + Send + Sync>;

struct ServerState {
    expected_token: String,
    received: Vec<Value>,
    reply_fn: ReplyFn,
    fail_first: usize,
    redirect_to: Option<String>,
    redirect_hits: usize,
}

async fn handle_playback(
    State(state): State<Arc<Mutex<ServerState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, HeaderMap, Json<Value>) {
    let (delay, reply) = {
        let mut guard = state.lock().unwrap();
        let expected = format!("Bearer {}", guard.expected_token);
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth != expected {
            return (
                StatusCode::UNAUTHORIZED,
                HeaderMap::new(),
                Json(json!({ "ok": false })),
            );
        }
        if let Some(location) = guard.redirect_to.clone() {
            guard.redirect_hits += 1;
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert("location", location.parse().unwrap());
            return (
                StatusCode::TEMPORARY_REDIRECT,
                resp_headers,
                Json(json!({ "ok": false })),
            );
        }
        if guard.fail_first > 0 {
            guard.fail_first -= 1;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                HeaderMap::new(),
                Json(json!({ "ok": false })),
            );
        }
        let (delay, reply) = (guard.reply_fn)(&body);
        guard.received.push(body);
        (delay, reply)
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    (StatusCode::OK, HeaderMap::new(), Json(reply))
}

fn spawn_test_server(
    token: &str,
    reply_fn: impl Fn(&Value) -> Value + Send + Sync + 'static,
    fail_first: usize,
) -> (String, Arc<Mutex<ServerState>>, tokio::runtime::Runtime) {
    spawn_delayed_test_server(
        token,
        move |event| (Duration::ZERO, reply_fn(event)),
        fail_first,
    )
}

fn spawn_delayed_test_server(
    token: &str,
    reply_fn: impl Fn(&Value) -> (Duration, Value) + Send + Sync + 'static,
    fail_first: usize,
) -> (String, Arc<Mutex<ServerState>>, tokio::runtime::Runtime) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let state = Arc::new(Mutex::new(ServerState {
        expected_token: token.to_owned(),
        received: Vec::new(),
        reply_fn: Box::new(reply_fn),
        fail_first,
        redirect_to: None,
        redirect_hits: 0,
    }));
    let app = Router::new()
        .route("/playback", post(handle_playback))
        .with_state(state.clone());
    let addr = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    (
        format!("http://127.0.0.1:{}/playback", addr.port()),
        state,
        runtime,
    )
}

fn write_private_config(path: &std::path::Path, endpoint: &str, token: &str) {
    std::fs::write(
        path,
        serde_json::to_vec(&json!({
            "endpoint": endpoint,
            "pairingToken": token
        }))
        .unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn wait_for<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

#[test]
fn bridge_delivers_events_applies_start_position_skips_intro_and_resolves_eof_from_ended_reply() {
    let token = "test-pairing-token-123";
    // Simulate BufferButler's async readability probe: `loaded` returns nextEpisode=null,
    // while `ended` returns the resolved next episode.
    let (endpoint, state, _rt) = spawn_test_server(
        token,
        |event| {
            let is_ended = event.get("event").and_then(Value::as_str) == Some("ended");
            json!({
                "ok": true,
                "intro": { "start": 90.0, "end": 180.0, "source": "introdb" },
                "credits": { "start": 1300.0, "end": 1380.0, "source": "theintrodb" },
                "nextEpisode": if is_ended {
                    json!({ "path": "/Volumes/anime/Show/S01E02.mkv", "start": 45.0 })
                } else {
                    Value::Null
                },
                "controlsEpisodeSequence": true,
                "startPosition": 100.0
            })
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    assert!(client.is_paired());

    let path = PathBuf::from("/Volumes/anime/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let mut playback = PlaybackState {
        position: 0.0,
        duration: 1420.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);

    // Wait for reply to arrive and trigger one-shot startPosition seek to 100s.
    let mut seek_target = None;
    assert!(wait_for(Duration::from_secs(3), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.seek_to.is_some() {
            seek_target = actions.seek_to;
            return true;
        }
        false
    }));
    assert_eq!(seek_target, Some(100.0));

    // Inside 90..180 the Intro button must be active.
    playback.position = 100.0;
    client.on_seek(100.0, &playback, false);
    let _ = client.on_tick(Some(&path), &playback, true, true, false);
    let skip = client
        .active_skip()
        .expect("intro skip should be active at 100s");
    assert_eq!(skip.kind, SkipKind::Intro);
    assert_eq!(skip.marker.end, 180.0);

    // prepare_skip validates without emitting; confirm_skip emits only after seek succeeds.
    let target = client
        .prepare_skip(skip.generation, SkipKind::Intro, &playback)
        .expect("intro skip target");
    assert_eq!(target, 180.0);
    client.confirm_skip(skip.generation, SkipKind::Intro, target, &playback);
    assert!(client.active_skip().is_none());

    // Move into credits at 1320s -> confirm Credits skip emits skipped="credits".
    playback.position = 1320.0;
    let _ = client.on_tick(Some(&path), &playback, true, true, false);
    let credits = client
        .active_skip()
        .expect("credits skip should be active at 1320s");
    assert_eq!(credits.kind, SkipKind::Credits);
    let credits_target = client
        .prepare_skip(credits.generation, SkipKind::Credits, &playback)
        .expect("credits skip target");
    assert_eq!(credits_target, 1380.0);
    client.confirm_skip(
        credits.generation,
        SkipKind::Credits,
        credits_target,
        &playback,
    );

    // EOF returns Pending first, then resolves Queue(S01E02) from the reply to `ended`.
    playback.position = 1420.0;
    assert_eq!(client.on_eof(&playback), EofDecision::Pending);
    let mut resolved = None;
    assert!(wait_for(Duration::from_secs(3), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.eof_decision.is_some() {
            resolved = actions.eof_decision;
            return true;
        }
        false
    }));
    assert_eq!(
        resolved,
        Some(EofDecision::Queue(QueuedEpisode {
            path: PathBuf::from("/Volumes/anime/Show/S01E02.mkv"),
            start: 45.0,
        }))
    );

    // Shutdown flushes a final "closed" event cleanly.
    client.shutdown(&playback);

    let received = state.lock().unwrap().received.clone();
    let events: Vec<&str> = received
        .iter()
        .filter_map(|v| v.get("event").and_then(Value::as_str))
        .collect();
    assert!(events.contains(&"loaded"), "events: {events:?}");
    assert!(events.contains(&"ended"), "events: {events:?}");
    assert!(events.contains(&"closed"), "events: {events:?}");
    assert!(received.iter().all(|v| v["player"] == "flick"));
    assert!(
        received
            .iter()
            .any(|v| v["skipped"] == "intro" && v["seeking"] == true)
    );
    assert!(received.iter().any(|v| {
        v["skipped"] == "credits"
            && v["seeking"] == true
            && v["position"].as_f64().is_some_and(|p| p >= 1380.0)
    }));
}

#[test]
fn credits_skip_to_full_duration_meets_99_percent_watched_threshold() {
    let token = "credits-eof-99-token";
    let (endpoint, state, _rt) = spawn_test_server(
        token,
        |_| {
            json!({
                "ok": true,
                "credits": { "start": 1320.0, "end": 1420.0, "source": "theintrodb" },
                "controlsEpisodeSequence": true
            })
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/anime/Show/S01E03.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let mut playback = PlaybackState {
        position: 1330.0,
        duration: 1420.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(3), || {
        let _ = client.on_tick(Some(&path), &playback, true, true, false);
        client
            .active_skip()
            .is_some_and(|seg| seg.kind == SkipKind::Credits)
    }));

    let credits = client.active_skip().unwrap();
    let target = client
        .prepare_skip(credits.generation, SkipKind::Credits, &playback)
        .unwrap();
    assert_eq!(target, 1420.0);

    // Under keep-open=yes, confirmed EOF returns full duration (1420.0) so the
    // emitted credits checkpoint satisfies even a 99% watched threshold.
    playback.position = 1420.0;
    client.confirm_skip(credits.generation, SkipKind::Credits, 1420.0, &playback);
    client.shutdown(&playback);

    let received = state.lock().unwrap().received.clone();
    let credits_event = received
        .iter()
        .find(|v| v["skipped"] == "credits" && v["seeking"] == true)
        .expect("credits skip checkpoint must be delivered");
    let pos = credits_event["position"].as_f64().unwrap();
    let dur = credits_event["duration"].as_f64().unwrap();
    assert!(
        pos / dur >= 0.99,
        "credits skip ratio {pos}/{dur} must meet 99% watched threshold"
    );
}

#[test]
fn bridge_retries_transient_500_and_resolves_stop_at_eof_when_autoplay_disabled() {
    let token = "retry-token";
    let (endpoint, state, _rt) = spawn_test_server(
        token,
        |_| {
            json!({
                "ok": true,
                "intro": null,
                "credits": null,
                "nextEpisode": null,
                "controlsEpisodeSequence": true
            })
        },
        1,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 50.0,
        duration: 1000.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);

    // First attempt returns 500; retry after 1s succeeds.
    assert!(wait_for(Duration::from_secs(4), || {
        let _ = client.on_tick(Some(&path), &playback, true, true, false);
        !state.lock().unwrap().received.is_empty()
    }));

    assert_eq!(client.on_eof(&playback), EofDecision::Pending);
    let mut eof_decision = None;
    assert!(wait_for(Duration::from_secs(3), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.eof_decision.is_some() {
            eof_decision = actions.eof_decision;
            return true;
        }
        false
    }));
    assert_eq!(eof_decision, Some(EofDecision::Stop));
    client.shutdown(&playback);
}

#[test]
fn unpaired_or_world_readable_config_stays_disabled_and_tracks_mode_changes() {
    let dir = tempfile::tempdir().unwrap();
    let missing_client = BufferButlerClient::new(Some(dir.path().join("missing.json")));
    assert!(!missing_client.is_paired());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cfg_path = dir.path().join("bufferbutler.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_vec(&json!({
                "endpoint": "http://127.0.0.1:37891/playback",
                "pairingToken": "secret"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut client = BufferButlerClient::new(Some(cfg_path.clone()));
        assert!(!client.is_paired(), "0644 pairing file must be rejected");

        // Tightening permissions in place (same inode/size/mtime) must re-enable pairing.
        let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
        let chapters: [ChapterInfo<'_>; 0] = [];
        let playback = PlaybackState {
            position: 0.0,
            duration: 1000.0,
            paused: false,
            speed: 1.0,
            chapters: &chapters,
        };
        std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        client.on_file_loaded(&path, &playback);
        assert!(
            client.is_paired(),
            "tightening mode to 0600 must enable pairing"
        );

        // Loosening permissions in place must immediately disable pairing.
        std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        client.on_file_loaded(&path, &playback);
        assert!(
            !client.is_paired(),
            "loosening mode to 0644 must disable pairing"
        );
        client.shutdown(&playback);
    }
}

#[test]
fn bridge_does_not_follow_http_redirects() {
    let token = "redir-token";
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_clone = target_hits.clone();
    let target_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let target_addr = target_rt.block_on(async move {
        let app = Router::new().fallback(any(move || {
            let hits = target_hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let target_endpoint = format!("http://127.0.0.1:{}/playback", target_addr.port());

    let (endpoint, state, _rt1) = spawn_test_server(token, |_| json!({ "ok": true }), 0);
    state.lock().unwrap().redirect_to = Some(target_endpoint);

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 10.0,
        duration: 1000.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };
    client.on_file_loaded(&path, &playback);
    assert!(
        wait_for(Duration::from_secs(3), || {
            state.lock().unwrap().redirect_hits > 0
        }),
        "source endpoint must have served the redirect"
    );
    std::thread::sleep(Duration::from_millis(100));
    client.shutdown(&playback);
    assert_eq!(
        target_hits.load(Ordering::SeqCst),
        0,
        "redirect target must receive zero requests of any HTTP method"
    );
}

#[test]
fn delayed_first_eof_reply_does_not_resolve_second_eof() {
    let token = "eof-seq-token";
    let ended_count = Arc::new(AtomicUsize::new(0));
    let ended_count_clone = ended_count.clone();
    let (endpoint, state, _rt) = spawn_delayed_test_server(
        token,
        move |event| {
            if event.get("event").and_then(Value::as_str) == Some("ended") {
                let n = ended_count_clone.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return (
                        Duration::from_millis(150),
                        json!({
                            "ok": true,
                            "nextEpisode": null,
                            "controlsEpisodeSequence": true
                        }),
                    );
                }
                return (
                    Duration::from_millis(150),
                    json!({
                        "ok": true,
                        "nextEpisode": { "path": "/Volumes/tv/Show/S01E02.mkv", "start": 12.0 },
                        "controlsEpisodeSequence": true
                    }),
                );
            }
            (
                Duration::ZERO,
                json!({
                    "ok": true,
                    "nextEpisode": null,
                    "controlsEpisodeSequence": true
                }),
            )
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 990.0,
        duration: 1000.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(3), || {
        let _ = client.on_tick(Some(&path), &playback, true, true, false);
        ended_count.load(Ordering::SeqCst) == 0 && state.lock().unwrap().received.len() == 1
    }));

    // First EOF is sent (its reply is delayed 150ms and would return Stop),
    // then the user immediately seeks back and hits EOF a second time.
    assert_eq!(client.on_eof(&playback), EofDecision::Pending);
    client.cancel_eof();
    assert_eq!(client.on_eof(&playback), EofDecision::Pending);

    // Wait for the pending EOF to resolve: it must ignore the first ended reply
    // (Stop) and resolve to Queue(S01E02) from the second ended reply.
    let mut resolved = None;
    assert!(wait_for(Duration::from_secs(3), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.eof_decision.is_some() {
            resolved = actions.eof_decision;
            return true;
        }
        false
    }));
    assert_eq!(
        resolved,
        Some(EofDecision::Queue(QueuedEpisode {
            path: PathBuf::from("/Volumes/tv/Show/S01E02.mkv"),
            start: 12.0,
        }))
    );
    client.shutdown(&playback);
}

#[test]
fn unpairing_during_pending_eof_emits_unmanaged_fallback() {
    let token = "unpair-eof-token";
    let (endpoint, state, _rt) = spawn_delayed_test_server(
        token,
        |event| {
            let delay = if event.get("event").and_then(Value::as_str) == Some("ended") {
                Duration::from_secs(5)
            } else {
                Duration::ZERO
            };
            (
                delay,
                json!({
                    "ok": true,
                    "nextEpisode": null,
                    "controlsEpisodeSequence": true
                }),
            )
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path.clone()));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 995.0,
        duration: 1000.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(3), || {
        let _ = client.on_tick(Some(&path), &playback, true, true, false);
        state.lock().unwrap().received.len() == 1
    }));

    assert_eq!(client.on_eof(&playback), EofDecision::Pending);
    // Remove pairing file while ended reply is still pending.
    std::fs::remove_file(&cfg_path).unwrap();

    // Config refresh happens within CONFIG_CHECK_INTERVAL (3s); once refreshed,
    // on_tick must emit Unmanaged once so Flick's local autoplay fallback runs.
    let mut resolved = None;
    assert!(wait_for(Duration::from_secs(4), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.eof_decision.is_some() {
            resolved = actions.eof_decision;
            return true;
        }
        false
    }));
    assert_eq!(resolved, Some(EofDecision::Unmanaged));
    assert!(!client.is_paired());
    client.shutdown(&playback);
}

#[test]
fn delayed_loaded_reply_crossing_unpair_or_same_token_repair_does_not_seek() {
    let token = "stale-pair-token";
    let (endpoint, state, _rt) = spawn_test_server(
        token,
        |_| {
            json!({
                "ok": true,
                "startPosition": 240.0,
                "controlsEpisodeSequence": true
            })
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path.clone()));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 0.0,
        duration: 1200.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    // Case 1: loaded reply arrives in worker.rx, then pairing file is removed before
    // the next UI tick (exercised through on_tick alone, within CONFIG_CHECK_INTERVAL).
    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(2), || {
        !state.lock().unwrap().received.is_empty()
    }));
    std::thread::sleep(Duration::from_millis(50));
    std::fs::remove_file(&cfg_path).unwrap();
    let actions = client.on_tick(Some(&path), &playback, true, true, false);
    assert!(!client.is_paired());
    assert_eq!(
        actions.seek_to, None,
        "queued loaded reply must not seek after unpairing"
    );

    // Case 2: loaded reply arrives, then the file is deleted and recreated with the
    // EXACT SAME token (atomic replace -> new inode) without an intermediate check.
    write_private_config(&cfg_path, &endpoint, token);
    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(2), || {
        state.lock().unwrap().received.len() >= 2
    }));
    std::thread::sleep(Duration::from_millis(50));
    let tmp_path = dir.path().join("bufferbutler.new.json");
    write_private_config(&tmp_path, &endpoint, token);
    std::fs::rename(&tmp_path, &cfg_path).unwrap();
    let actions = client.on_tick(Some(&path), &playback, true, true, false);
    assert!(client.is_paired());
    assert_eq!(
        actions.seek_to, None,
        "stale reply must not seek after same-token file replacement"
    );
    client.shutdown(&playback);
}

#[test]
fn direct_repair_during_pending_eof_reissues_ended_under_new_pairing() {
    let token_a = "pair-eof-token-a";
    let token_b = "pair-eof-token-b";
    let (endpoint_a, state_a, _rt_a) = spawn_delayed_test_server(
        token_a,
        |event| {
            let delay = if event.get("event").and_then(Value::as_str) == Some("ended") {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            };
            (
                delay,
                json!({
                    "ok": true,
                    "nextEpisode": null,
                    "controlsEpisodeSequence": true
                }),
            )
        },
        0,
    );
    let (endpoint_b, _state_b, _rt_b) = spawn_test_server(
        token_b,
        |_| {
            json!({
                "ok": true,
                "nextEpisode": { "path": "/Volumes/tv/Show/S01E02.mkv", "start": 15.0 },
                "controlsEpisodeSequence": true
            })
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint_a, token_a);

    let mut client = BufferButlerClient::new(Some(cfg_path.clone()));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 995.0,
        duration: 1000.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(3), || {
        let _ = client.on_tick(Some(&path), &playback, true, true, false);
        !state_a.lock().unwrap().received.is_empty()
    }));

    assert_eq!(client.on_eof(&playback), EofDecision::Pending);
    // Replace pairing config directly with a new valid pairing while EOF is pending.
    let tmp_path = dir.path().join("bufferbutler.b.json");
    write_private_config(&tmp_path, &endpoint_b, token_b);
    std::fs::rename(&tmp_path, &cfg_path).unwrap();

    let mut resolved = None;
    assert!(wait_for(Duration::from_secs(5), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.eof_decision.is_some() {
            resolved = actions.eof_decision;
            return true;
        }
        false
    }));
    assert_eq!(
        resolved,
        Some(EofDecision::Queue(QueuedEpisode {
            path: PathBuf::from("/Volumes/tv/Show/S01E02.mkv"),
            start: 15.0,
        }))
    );
    client.shutdown(&playback);
}

#[test]
fn truncated_200_reply_retries_same_sequence_and_applies_start_position() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let seen_sequences: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen_sequences.clone();
    let addr = rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut attempt = 0usize;
            while let Ok((mut stream, _)) = listener.accept().await {
                attempt += 1;
                let mut raw = Vec::new();
                let mut tmp = [0u8; 1024];
                let header_end = loop {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break raw.len();
                    }
                    raw.extend_from_slice(&tmp[..n]);
                };
                let headers = String::from_utf8_lossy(&raw[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                }
                if let Ok(v) = serde_json::from_slice::<Value>(
                    &raw[header_end..(header_end + content_len).min(raw.len())],
                ) && let Some(seq) = v.get("sequence").and_then(Value::as_u64)
                {
                    seen_clone.lock().unwrap().push(seq);
                }
                if attempt == 1 {
                    // Send 200 OK headers with truncated JSON body and close the socket.
                    let partial = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 40\r\n\r\n{\"ok\":true,\"start";
                    let _ = stream.write_all(partial).await;
                    let _ = stream.shutdown().await;
                } else if attempt == 2 {
                    // Empty 200 OK must also retry rather than silently dropping the reply.
                    let empty = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                    let _ = stream.write_all(empty).await;
                    let _ = stream.shutdown().await;
                } else {
                    let body = r#"{"ok":true,"startPosition":185.0,"controlsEpisodeSequence":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            }
        });
        addr
    });

    let endpoint = format!("http://127.0.0.1:{}/playback", addr.port());
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, "trunc-token");

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 0.0,
        duration: 1200.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    let mut seek_to = None;
    assert!(wait_for(Duration::from_secs(6), || {
        let actions = client.on_tick(Some(&path), &playback, true, true, false);
        if actions.seek_to.is_some() {
            seek_to = actions.seek_to;
            return true;
        }
        false
    }));
    assert_eq!(seek_to, Some(185.0));
    let seqs = seen_sequences.lock().unwrap().clone();
    assert!(
        seqs.len() >= 3 && seqs[0] == seqs[1] && seqs[1] == seqs[2],
        "retries must reuse the same sequence number across truncated and empty 200 replies: {seqs:?}"
    );
    client.shutdown(&playback);
}

#[test]
fn shutdown_retries_early_failed_in_flight_skip_within_budget() {
    let token = "shutdown-skip-retry-token";
    let credits_in_flight = Arc::new(AtomicUsize::new(0));
    let credits_in_flight_srv = credits_in_flight.clone();
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let received_srv = received.clone();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let addr =
        rt.block_on(async move {
            let app = Router::new().route(
            "/playback",
            post(move |Json(body): Json<Value>| {
                let credits_counter = credits_in_flight_srv.clone();
                let log = received_srv.clone();
                let release_slot = release_rx.clone();
                async move {
                    if body.get("skipped").and_then(Value::as_str) == Some("credits") {
                        let attempt = credits_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt == 1 {
                            // Hold the first credits skip in flight until shutdown() is
                            // waiting inside its grace window, then return 503.
                            let rx = release_slot.lock().unwrap().take();
                            if let Some(rx) = rx {
                                let _ = rx.await;
                            }
                            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false })));
                        }
                    }
                    log.lock().unwrap().push(body);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "credits": { "start": 1320.0, "end": 1420.0, "source": "theintrodb" }
                        })),
                    )
                }
            }),
        );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            addr
        });
    let endpoint = format!("http://127.0.0.1:{}/playback", addr.port());

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/tv/Show/S01E04.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let mut playback = PlaybackState {
        position: 1330.0,
        duration: 1420.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(3), || {
        let _ = client.on_tick(Some(&path), &playback, true, true, false);
        client
            .active_skip()
            .is_some_and(|seg| seg.kind == SkipKind::Credits)
    }));

    let credits = client.active_skip().unwrap();
    let target = client
        .prepare_skip(credits.generation, SkipKind::Credits, &playback)
        .unwrap();
    playback.position = target;
    client.confirm_skip(credits.generation, SkipKind::Credits, target, &playback);
    // Wait until the first credits skip is held open at the server, start shutdown
    // on a helper thread so it enters the shutdown grace wait, then release the 503.
    assert!(wait_for(Duration::from_secs(2), || {
        credits_in_flight.load(Ordering::SeqCst) == 1
    }));
    let shutdown_handle = std::thread::spawn(move || {
        let empty: [ChapterInfo<'_>; 0] = [];
        let final_state = PlaybackState {
            position: target,
            duration: 1420.0,
            paused: false,
            speed: 1.0,
            chapters: &empty,
        };
        client.shutdown(&final_state);
    });
    std::thread::sleep(Duration::from_millis(50));
    let _ = release_tx.send(());
    shutdown_handle.join().unwrap();

    let events = received.lock().unwrap().clone();
    assert!(
        credits_in_flight.load(Ordering::SeqCst) >= 2,
        "credits skip must have been retried during shutdown"
    );
    assert!(
        events.iter().any(|v| v["skipped"] == "credits"),
        "early failed in-flight credits skip must be retried during shutdown flush: {events:?}"
    );
}

#[test]
fn shutdown_interrupts_slow_in_flight_request_within_flush_budget() {
    let token = "slow-shutdown-token";
    let (endpoint, state, _rt) = spawn_delayed_test_server(
        token,
        |event| {
            let delay = if event.get("event").and_then(Value::as_str) == Some("loaded") {
                Duration::from_secs(5)
            } else {
                Duration::ZERO
            };
            (delay, json!({ "ok": true }))
        },
        0,
    );

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("bufferbutler.json");
    write_private_config(&cfg_path, &endpoint, token);

    let mut client = BufferButlerClient::new(Some(cfg_path));
    let path = PathBuf::from("/Volumes/tv/Show/S01E01.mkv");
    let chapters: [ChapterInfo<'_>; 0] = [];
    let playback = PlaybackState {
        position: 30.0,
        duration: 1200.0,
        paused: false,
        speed: 1.0,
        chapters: &chapters,
    };

    client.on_file_loaded(&path, &playback);
    assert!(wait_for(Duration::from_secs(2), || {
        !state.lock().unwrap().received.is_empty()
    }));

    let started = Instant::now();
    client.shutdown(&playback);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1200),
        "shutdown should interrupt slow in-flight request instead of blocking 3s+: {elapsed:?}"
    );
    let received = state.lock().unwrap().received.clone();
    assert!(
        received
            .iter()
            .any(|v| v.get("event").and_then(Value::as_str) == Some("closed")),
        "final closed checkpoint should still be flushed: {received:?}"
    );
}
