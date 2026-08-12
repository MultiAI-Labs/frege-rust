//! Mapping Frege's `error` envelope onto typed errors.

mod common;

use common::{client, PROJECT_ID};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn a_validation_failure_keeps_code_fields_and_request_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/place_order/invoke"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "error": {
                "code": "validation_failed",
                "message": "the request could not be processed",
                "request_id": "req_01J8ZK",
                "fields": {"quantity": "this argument is required by the tool's input schema"},
            }
        })))
        .mount(&server)
        .await;

    let err = client(&server)
        .invoke(PROJECT_ID, "place_order")
        .send()
        .await
        .expect_err("Frege refused the call");

    let api = err.api().expect("a Frege API error");
    assert_eq!(api.status, 422);
    assert_eq!(api.code, "validation_failed");
    assert!(api.is_validation());
    assert_eq!(
        api.fields["quantity"],
        "this argument is required by the tool's input schema"
    );
    // The request id is what support asks for, so it must survive the mapping.
    assert_eq!(err.request_id(), Some("req_01J8ZK"));
    assert!(err.to_string().contains("req_01J8ZK"));
}

/// The key really was on the wire — the mock only answers when it is — and the
/// error it produced still does not carry it, in `Display` or in `Debug`.
#[tokio::test]
async fn a_rejected_token_is_an_auth_error_and_never_echoed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header(
            "authorization",
            format!("Bearer {}", common::API_KEY).as_str(),
        ))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"code": "unauthorized", "message": "you must be authenticated"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let err = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect_err("401");

    assert!(err.is_auth());
    assert_eq!(err.status(), Some(401));
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains(common::API_KEY), "leaked: {rendered}");
}

/// `Display` on an upstream failure was already careful. `Debug` is what
/// `tracing::error!(?err)`, `anyhow`'s `{:?}` and a panic message all reach for,
/// and the body it was printing is the customer's own data.
#[tokio::test]
async fn an_upstream_failure_never_prints_the_customers_data() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "tool_name": "get_customer",
                "method": "GET",
                "url": "https://api.broker.example/v1/customer?access_token=sk_live_9",
                "status_code": 403,
                "body": "{\"customer_ssn\":\"078-05-1120\",\"balance\":91234.55}",
            }
        })))
        .mount(&server)
        .await;

    let err = client(&server)
        .invoke(PROJECT_ID, "get_customer")
        .send()
        .await
        .expect("Frege accepted the call")
        .error_for_upstream_status()
        .expect_err("the upstream refused");

    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains("078-05-1120"), "leaked: {rendered}");
    assert!(!rendered.contains("91234.55"), "leaked: {rendered}");
    assert!(!rendered.contains("sk_live_9"), "leaked: {rendered}");
    // Still says which call failed and how.
    assert!(rendered.contains("get_customer"), "{rendered}");
    assert!(rendered.contains("403"), "{rendered}");
    // And the body is still there for whoever asks for it on purpose.
    assert!(err
        .upstream()
        .expect("upstream")
        .body
        .contains("078-05-1120"));
}

/// A tool call carries OTPs, account numbers and amounts. The builder holding
/// them must not hand them to a log through a derived `Debug`.
#[tokio::test]
async fn a_builder_never_prints_the_tool_arguments() {
    let server = MockServer::start().await;

    let call = client(&server)
        .invoke(PROJECT_ID, "transfer")
        .arg("account", "GB29NWBK60161331926819")
        .arg("amount", 50000)
        .arg("otp", "918273");

    let printed = format!("{call:?}");
    assert!(
        !printed.contains("GB29NWBK60161331926819"),
        "leaked: {printed}"
    );
    assert!(!printed.contains("918273"), "leaked: {printed}");
    assert!(!printed.contains("50000"), "leaked: {printed}");
    // Still worth printing: which tool, for whom, and how many arguments.
    assert!(printed.contains("transfer"), "{printed}");
    assert!(printed.contains('3'), "{printed}");
}

/// A `TokenSource` that fails is usually the whole outage. The reason must reach
/// the operator, who has `{}` in front of them, not only `{:?}`.
#[tokio::test]
async fn a_failing_token_source_explains_itself_in_display() {
    struct BrokenVault;

    #[frege::async_trait]
    impl frege::TokenSource for BrokenVault {
        async fn token(&self) -> Result<String, frege::BoxError> {
            Err("vault: 503 from https://vault.internal, lease expired".into())
        }
    }

    let server = MockServer::start().await;
    let frege = frege::Client::builder()
        .token_source(BrokenVault)
        .base_url(server.uri())
        .build()
        .expect("client builds");

    let err = frege
        .list_operations(PROJECT_ID)
        .await
        .expect_err("no token");

    assert!(
        err.to_string().contains("lease expired"),
        "Display threw the cause away: {err}"
    );
    assert_eq!(common::request_count(&server).await, 0);
}

#[tokio::test]
async fn a_missing_project_is_a_not_found_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": "not_found", "message": "the requested resource could not be found"}
        })))
        .mount(&server)
        .await;

    let err = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect_err("404");

    assert!(err.api().expect("api error").is_not_found());
}

#[tokio::test]
async fn a_gateway_that_answers_before_frege_still_produces_a_readable_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>502 Bad Gateway</html>"))
        .mount(&server)
        .await;

    let err = client(&server)
        .invoke(PROJECT_ID, "place_order")
        .send()
        .await
        .expect_err("502");

    let api = err.api().expect("api error");
    assert_eq!(api.status, 502);
    assert!(api.message.contains("Bad Gateway"), "{}", api.message);
}

#[tokio::test]
async fn a_response_that_is_not_the_expected_shape_is_a_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": "not a list"})))
        .mount(&server)
        .await;

    let err = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect_err("wrong shape");

    assert!(matches!(err, frege::Error::Decode(_)), "{err:?}");
}
