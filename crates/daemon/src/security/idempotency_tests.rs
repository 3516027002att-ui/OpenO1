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
            store.claim(&key(i), "a"),
            ClaimOutcome::Leader { .. }
        ));
    }
    assert!(matches!(store.claim(&key(16), "a"), ClaimOutcome::Full));
    assert!(matches!(store.claim(&key(0), "a"), ClaimOutcome::Wait(_)));
    store.finish(
        key(0),
        1,
        Some(CachedIdempotentResponse::unknown_rollback()),
    );
    assert!(matches!(
        store.claim(&key(0), "b"),
        ClaimOutcome::Leader { .. }
    ));
    // A late finalizer cannot displace the newer operation.
    store.finish(key(0), 1, None);
    assert!(matches!(store.claim(&key(0), "b"), ClaimOutcome::Wait(_)));
}
