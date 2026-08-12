//! What is retried, and — more importantly — what is not.

mod common;

use std::time::{Duration, Instant};

use common::{client, client_with, request_count, PROJECT_ID};
use frege::RetryPolicy;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn an_idempotent_get_is_retried_after_a_503() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/operations"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/operations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .with_priority(2)
        .mount(&server)
        .await;

    let operations = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect("the retry succeeds");

    assert!(operations.is_empty());
    assert_eq!(request_count(&server).await, 2);
}

/// The header is the instruction, so the test has to prove the client waited
/// *that* long. Counting the requests alone would pass with no header at all.
#[tokio::test]
async fn a_429_is_retried_and_retry_after_is_honoured() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .with_priority(2)
        .mount(&server)
        .await;

    let started = Instant::now();
    client(&server)
        .list_tasks(PROJECT_ID, Some(10))
        .await
        .expect("the retry succeeds");
    let waited = started.elapsed();

    assert_eq!(request_count(&server).await, 2);
    assert!(
        waited >= Duration::from_secs(1),
        "came back after {waited:?}, so the header was ignored"
    );
}

/// `Retry-After: 0` from an overloaded gateway must not delete the backoff: a
/// fleet that all came back instantly is the stampede the jitter exists to
/// prevent. The header raises the wait, it never lowers it.
#[tokio::test]
async fn retry_after_zero_does_not_delete_the_backoff() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .with_priority(2)
        .mount(&server)
        .await;

    let frege = common::client_with_backoff(
        &server,
        RetryPolicy::default(),
        Duration::from_millis(400),
        Duration::from_millis(400),
    );

    let started = Instant::now();
    frege
        .list_operations(PROJECT_ID)
        .await
        .expect("the retry succeeds");
    let waited = started.elapsed();

    assert_eq!(request_count(&server).await, 2);
    // Equal jitter: at least half the window, whatever the header said.
    assert!(
        waited >= Duration::from_millis(200),
        "came back after {waited:?}, so the header deleted the backoff"
    );
}

/// A pause too long to hold a request handler for is handed to the caller — with
/// the pause attached, or they cannot schedule the work the design assumes they
/// will.
#[tokio::test]
async fn a_long_retry_after_is_returned_to_the_caller_with_the_delay() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "120")
                .set_body_json(json!({
                    "error": {"code": "rate_limited", "message": "too many requests"}
                })),
        )
        .mount(&server)
        .await;

    let started = Instant::now();
    let err = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect_err("429");

    assert!(started.elapsed() < Duration::from_secs(5), "it slept");
    assert_eq!(request_count(&server).await, 1, "no retry was attempted");
    assert_eq!(err.status(), Some(429));
    assert_eq!(err.retry_after(), Some(Duration::from_secs(120)));
    assert!(err.api().expect("api error").is_rate_limited());
}

/// A connect failure means the request may never have been seen, so an
/// idempotent `GET` is worth sending again. Nothing else in the suite exercises
/// the transport branch.
#[tokio::test]
async fn a_connect_failure_is_retried_on_a_get() {
    // A port nothing is listening on: bind one, learn its number, drop it.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = closed.local_addr().expect("addr").port();
    drop(closed);

    let frege = frege::Client::builder()
        .api_key(common::API_KEY)
        .base_url(format!("http://127.0.0.1:{port}"))
        .timeout(Duration::from_secs(2))
        .retry(
            RetryPolicy::default()
                .max_retries(2)
                .initial_backoff(Duration::from_millis(100))
                .max_backoff(Duration::from_millis(100)),
        )
        .build()
        .expect("client builds");

    let started = Instant::now();
    let err = frege
        .list_operations(PROJECT_ID)
        .await
        .expect_err("nothing is listening");
    let waited = started.elapsed();

    assert!(matches!(err, frege::Error::Transport(_)), "{err:?}");
    // Two backoffs of at least half the 100ms window each.
    assert!(
        waited >= Duration::from_millis(100),
        "returned after {waited:?}, so it never retried"
    );
}

/// `timeout` bounds one attempt; this bounds the call. Without it a caller in a
/// request handler can be held for the timeout times the attempts.
#[tokio::test]
async fn a_total_timeout_cuts_off_a_slow_answer() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": []}))
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&server)
        .await;

    let frege = frege::Client::builder()
        .api_key(common::API_KEY)
        .base_url(server.uri())
        .timeout(Duration::from_secs(30))
        .total_timeout(Duration::from_millis(300))
        .build()
        .expect("client builds");

    let started = Instant::now();
    let err = frege
        .list_operations(PROJECT_ID)
        .await
        .expect_err("the deadline passes");
    let waited = started.elapsed();

    assert!(
        matches!(err, frege::Error::DeadlineExceeded { .. }),
        "{err:?}"
    );
    assert!(
        waited < Duration::from_secs(2),
        "held the caller for {waited:?} despite a 300ms deadline"
    );
}

/// The deadline also stops a backoff that would outlast it: sleeping past the
/// caller's own limit only to give up afterwards helps nobody.
#[tokio::test]
async fn a_backoff_that_would_outlast_the_deadline_is_not_slept_through() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let frege = frege::Client::builder()
        .api_key(common::API_KEY)
        .base_url(server.uri())
        .total_timeout(Duration::from_millis(200))
        .retry(
            RetryPolicy::default()
                .max_retries(5)
                .initial_backoff(Duration::from_millis(600))
                .max_backoff(Duration::from_millis(600)),
        )
        .build()
        .expect("client builds");

    let started = Instant::now();
    let err = frege.list_operations(PROJECT_ID).await.expect_err("503");
    let waited = started.elapsed();

    assert_eq!(
        err.status(),
        Some(503),
        "the answer that arrived is returned"
    );
    assert_eq!(request_count(&server).await, 1);
    assert!(
        waited < Duration::from_millis(300),
        "slept {waited:?} on a 200ms deadline"
    );
}

#[tokio::test]
async fn retries_are_bounded_and_the_last_error_is_returned() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": {"code": "server_error", "message": "the server encountered a problem"}
        })))
        .mount(&server)
        .await;

    let err = client_with(&server, RetryPolicy::default().max_retries(2))
        .list_operations(PROJECT_ID)
        .await
        .expect_err("still failing");

    assert_eq!(err.status(), Some(500));
    assert_eq!(
        request_count(&server).await,
        3,
        "one attempt plus two retries"
    );
}

/// Invoking a tool spends a real credential against a real API and may move
/// money, so it is sent exactly once no matter what comes back.
#[tokio::test]
async fn invoke_is_never_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/place_order/invoke"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let err = client(&server)
        .invoke(PROJECT_ID, "place_order")
        .arg("symbol", "AAPL")
        .send()
        .await
        .expect_err("503");

    assert_eq!(err.status(), Some(503));
    assert_eq!(request_count(&server).await, 1, "a write is sent once");
}

#[tokio::test]
async fn cancelling_a_task_is_never_retried_either() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tasks/task_01/cancel"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;

    client(&server)
        .cancel_task(PROJECT_ID, "task_01")
        .await
        .expect_err("502");

    assert_eq!(request_count(&server).await, 1);
}

#[tokio::test]
async fn a_client_error_is_never_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {"code": "forbidden", "message": "you do not have access to this project"}
        })))
        .mount(&server)
        .await;

    client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect_err("403");

    assert_eq!(request_count(&server).await, 1);
}

#[tokio::test]
async fn retries_can_be_switched_off() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    client_with(&server, RetryPolicy::none())
        .list_operations(PROJECT_ID)
        .await
        .expect_err("503");

    assert_eq!(request_count(&server).await, 1);
}
