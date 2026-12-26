use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::body::to_bytes;
use axum::middleware;
use axum::routing::post;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;
use crate::routes::ROLLBACK_PATH;

const URL: &str = "/v1/works/w/rollback?x=1";

#[tokio::test]
async fn deleting_a_chat_discards_creation_and_exact_route_receipts() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let runtime = openo1_runtime::OpenO1Runtime::open_in_dir(home.path()).await?;
    let security = SecurityConfig::new("test", 0, vec![]);
    let state = crate::DaemonState::new(
        runtime.clone(),
        security.clone(),
        0,
        CancellationToken::new(),
    );
    let app = crate::build_router(state);
    let create = |body| {
        let mut req = request("/v1/chats?origin=desktop", body);
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        app.clone().oneshot(req)
    };
    let explicit = r#"{"temporary":true,"id":"test_x","title_locked":false,"pinned":false}"#;
    for payload in [
        r#"{"temporary":true,"title_locked":false,"pinned":false}"#,
        explicit,
        explicit,
    ] {
        let original = create(payload).await?;
        assert_eq!(original.status(), StatusCode::CREATED);
        assert!(
            !original
                .headers()
                .contains_key(&HEADER_IDEMPOTENCY_REPLAYED)
        );
        let bytes = to_bytes(original.into_body(), 8192).await?;
        assert_eq!(
            replay(create(payload).await?, StatusCode::CREATED).await,
            bytes
        );
        let chat: serde_json::Value = serde_json::from_slice(&bytes)?;
        let id = chat["chat"]["id"].as_str().unwrap();
        let url = format!("/v1/chats/{}/interrupt?view=1", id.replace('_', "%5F"));
        let neighbor = format!("/v1/chats/{id}2/interrupt?view=1");
        for path in [&url, &neighbor] {
            assert_eq!(
                app.clone().oneshot(request(path, "{}")).await?.status(),
                StatusCode::OK
            );
            replay(
                app.clone().oneshot(request(path, "{}")).await?,
                StatusCode::OK,
            )
            .await;
        }
        let mut delete = request(&format!("/v1/chats/{id}"), "");
        *delete.method_mut() = Method::DELETE;
        assert_eq!(app.clone().oneshot(delete).await?.status(), StatusCode::OK);
        replay(
            app.clone().oneshot(request(&neighbor, "{}")).await?,
            StatusCode::OK,
        )
        .await;
        let inner = security.idempotency.inner.lock().unwrap();
        assert!(
            inner
                .order
                .iter()
                .all(|(_, _, key)| key.path.ends_with("2/interrupt?view=1"))
        );
        assert_eq!(inner.order.len(), inner.entries.len());
    }
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn deleted_chat_waiters_do_not_redispatch_or_replay_after_recreation() {
    let security = SecurityConfig::new("test", 0, vec![]);
    let writes = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let calls = writes.clone();
    let start = release.clone();
    let handler = move || {
        let index = calls.fetch_add(1, Ordering::Relaxed);
        let start = start.clone();
        async move {
            if index == 0 {
                start.notified().await;
                "old content"
            } else {
                "new content"
            }
        }
    };
    let app = Router::new()
        .route("/v1/chats/{id}/messages", post(handler.clone()))
        .route("/v1/chats/{id}/nodes/{node_id}/edit", post(handler.clone()))
        .route("/v1/chats/{id}/nodes/{node_id}/branch", post(handler))
        .layer(middleware::from_fn_with_state(
            security.clone(),
            security_and_idempotency_middleware,
        ));
    let path = "/v1/chats/t%2F1/messages";
    let mut leader = Box::pin(app.clone().oneshot(request(path, "{}")));
    let mut waiter = Box::pin(app.clone().oneshot(request(path, "{}")));
    assert!(futures::poll!(&mut leader).is_pending());
    assert!(futures::poll!(&mut waiter).is_pending());
    for op in ["edit", "branch"] {
        let url = format!("/v1/chats/t%2f1/nodes/n/{op}?variant=1");
        app.clone().oneshot(request(&url, "{}")).await.unwrap();
    }
    security.forget_chat_receipts("t/1");
    assert!(
        security
            .idempotency
            .inner
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
    assert_eq!(waiter.await.unwrap().status(), StatusCode::NOT_FOUND);
    let fresh = app.clone().oneshot(request(path, "new")).await.unwrap();
    assert_eq!(fresh.status(), StatusCode::OK);
    release.notify_one();
    assert_eq!(leader.await.unwrap().status(), StatusCode::NOT_FOUND);
    let cached = app.oneshot(request(path, "new")).await.unwrap();
    assert_eq!(replay(cached, StatusCode::OK).await, "new content");
    assert_eq!(writes.load(Ordering::Relaxed), 4);
}

fn request(url: &str, payload: &'static str) -> Request {
    Request::post(url)
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header(header::AUTHORIZATION, "Bearer test")
        .header(&HEADER_IDEMPOTENCY_KEY, "operation")
        .body(Body::from(payload))
        .unwrap()
}

fn fixture(
    respond: impl Fn() -> Response + Send + Sync + Clone + 'static,
) -> (Router, Arc<AtomicUsize>, Arc<Notify>) {
    let writes = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let calls = writes.clone();
    let start = release.clone();
    let handler = move || {
        let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
        let start = start.clone();
        async move {
            if first {
                start.notified().await;
            }
            respond()
        }
    };
    let router = Router::new()
        .route(ROLLBACK_PATH, post(handler.clone()))
        .route("/v1/other", post(handler))
        .layer(middleware::from_fn_with_state(
            SecurityConfig::new("test", 0, vec![]),
            security_and_idempotency_middleware,
        ));
    (router, writes, release)
}

async fn replay(response: Response, status: StatusCode) -> Bytes {
    assert_eq!(response.status(), status);
    let headers = response.headers();
    assert_eq!(headers[&HEADER_IDEMPOTENCY_REPLAYED], "true");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://localhost"
    );
    to_bytes(response.into_body(), MAX_IDEMPOTENCY_RESPONSE_BYTES)
        .await
        .unwrap()
}

#[tokio::test]
async fn rollback_shares_the_actual_receipt_including_disk_errors() {
    for code in [
        "ok",
        "work_rollback_partial",
        "work_rollback_bookkeeping_failed",
    ] {
        let (app, writes, release) = fixture(move || {
            if code == "ok" {
                return axum::Json(serde_json::json!({"work_id":"w"})).into_response();
            }
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, code, "disk receipt")
                .with_details(serde_json::json!({"work_id":"w","paths":["a"]}))
                .into_response()
        });
        let mut leader = Box::pin(app.clone().oneshot(request(URL, "{}")));
        let mut follower = Box::pin(app.clone().oneshot(request(URL, "{}")));
        assert!(futures::poll!(&mut leader).is_pending());
        assert!(futures::poll!(&mut follower).is_pending());
        let conflict = app.clone().oneshot(request(URL, "{ }")).await.unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        release.notify_one();
        let original = leader.await.unwrap();
        let status = original.status();
        let bytes = to_bytes(original.into_body(), 1024).await.unwrap();
        assert_eq!(replay(follower.await.unwrap(), status).await, bytes);
        let again = app.clone().oneshot(request(URL, "{}")).await.unwrap();
        assert_eq!(replay(again, status).await, bytes);
        let conflict = app.oneshot(request(URL, "{ }")).await.unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(writes.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn disconnected_or_uncacheable_rollback_never_transfers_execution() {
    for disconnect in [true, false] {
        let size = MAX_IDEMPOTENCY_RESPONSE_BYTES + 1;
        let (app, writes, release) = fixture(move || vec![3_u8; size].into_response());
        let mut leader = Box::pin(app.clone().oneshot(request(URL, "{}")));
        let mut follower = Box::pin(app.clone().oneshot(request(URL, "{}")));
        assert!(futures::poll!(&mut leader).is_pending());
        assert!(futures::poll!(&mut follower).is_pending());
        if disconnect {
            drop(leader);
        } else {
            release.notify_one();
            let original = leader.await.unwrap();
            assert_eq!(original.status(), StatusCode::OK);
            assert_eq!(
                to_bytes(original.into_body(), size).await.unwrap().len(),
                size
            );
        }
        let again = app.oneshot(request(URL, "{}")).await.unwrap();
        for response in [follower.await.unwrap(), again] {
            let bytes = replay(response, StatusCode::INTERNAL_SERVER_ERROR).await;
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["error"]["code"], "work_rollback_outcome_unknown");
        }
        assert_eq!(writes.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn rejected_rollback_and_ordinary_post_errors_do_not_bind_future_submissions() {
    for (url, status) in [
        (URL, StatusCode::CONFLICT),
        (URL, StatusCode::BAD_REQUEST),
        ("/v1/other", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let (app, writes, release) =
            fixture(move || ApiError::new(status, "test", "no").into_response());
        release.notify_one();
        for _ in 0..2 {
            let response = app.clone().oneshot(request(url, "{}")).await.unwrap();
            assert_eq!(response.status(), status);
            assert!(
                !response
                    .headers()
                    .contains_key(&HEADER_IDEMPOTENCY_REPLAYED)
            );
        }
        assert_eq!(writes.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn full_store_protects_active_claims_and_expires_uncertain_results() {
    let store = IdempotencyStore::new(16, Duration::ZERO);
    let key = |i: usize| IdempotencyLookupKey {
        path: URL.into(),
        key: i.to_string(),
    };
    for i in 0..16 {
        assert!(matches!(
            store.claim(&key(i), "a", None),
            ClaimOutcome::Leader { .. }
        ));
    }
    assert!(matches!(
        store.claim(&key(16), "a", None),
        ClaimOutcome::Full
    ));
    assert!(matches!(
        store.claim(&key(0), "a", None),
        ClaimOutcome::Wait(..)
    ));
    store.finish(
        key(0),
        1,
        Some(CachedIdempotentResponse::unknown_rollback()),
    );
    assert!(matches!(
        store.claim(&key(0), "b", None),
        ClaimOutcome::Leader { .. }
    ));
    // A late finalizer cannot displace the newer operation.
    store.finish(key(0), 1, None);
    assert!(matches!(
        store.claim(&key(0), "b", None),
        ClaimOutcome::Wait(..)
    ));
}
