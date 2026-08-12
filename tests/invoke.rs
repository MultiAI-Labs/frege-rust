//! Running a tool: the envelope, the JSON-string body, and the two statuses.

mod common;

use common::{client, PROJECT_ID};
use serde::Deserialize;
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn invoke_body(status_code: u16, body: &str) -> serde_json::Value {
    json!({
        "data": {
            "tool_name": "get_account_profile",
            "method": "GET",
            "url": "https://api.broker.example/v1/profile",
            "status_code": status_code,
            "body": body,
        }
    })
}

#[tokio::test]
async fn unwraps_the_data_envelope_and_authenticates() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/get_account_profile/invoke"))
        .and(header("authorization", "Bearer frege_sk_test_key"))
        .and(header("accept", "application/json"))
        .and(header("content-type", "application/json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(invoke_body(200, r#"{"id":42,"tier":"pro"}"#)),
        )
        .expect(1)
        .mount(&server)
        .await;

    let result = client(&server)
        .invoke(PROJECT_ID, "get_account_profile")
        .send()
        .await
        .expect("invoke succeeds");

    assert_eq!(result.tool_name, "get_account_profile");
    assert_eq!(result.status_code, 200);
    assert!(result.is_success());
}

#[tokio::test]
async fn sends_a_user_agent_naming_the_sdk() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(invoke_body(200, "{}")))
        .mount(&server)
        .await;

    client(&server)
        .invoke(PROJECT_ID, "get_account_profile")
        .send()
        .await
        .expect("invoke succeeds");

    let requests = server.received_requests().await.expect("recorded");
    let agent = requests[0]
        .headers
        .get("user-agent")
        .expect("user agent is set")
        .to_str()
        .expect("ascii");
    assert!(agent.starts_with("frege-rust/"), "got {agent}");
}

/// The upstream body arrives as a JSON *string*; a caller should not have to
/// parse it twice.
#[tokio::test]
async fn parses_the_json_string_body_and_keeps_the_raw_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(invoke_body(200, r#"{"id":42,"tier":"pro"}"#)),
        )
        .mount(&server)
        .await;

    let result = client(&server)
        .invoke(PROJECT_ID, "get_account_profile")
        .send()
        .await
        .expect("invoke succeeds");

    let parsed = result.json().expect("body parsed as JSON");
    assert_eq!(parsed["id"], 42);
    assert_eq!(result.body, r#"{"id":42,"tier":"pro"}"#);

    #[derive(Deserialize)]
    struct Profile {
        id: i64,
        tier: String,
    }
    let profile: Profile = result.json_as().expect("deserializes into a struct");
    assert_eq!(profile.id, 42);
    assert_eq!(profile.tier, "pro");
}

#[tokio::test]
async fn a_non_json_body_stays_text_and_is_not_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(invoke_body(200, "date,amount\n2026-08-01,12.5")),
        )
        .mount(&server)
        .await;

    let result = client(&server)
        .invoke(PROJECT_ID, "list_orders")
        .send()
        .await
        .expect("invoke succeeds");

    assert!(result.json().is_none());
    assert!(result.body.starts_with("date,amount"));
}

/// A 200 from Frege can carry a 403 from the upstream. The two must not be
/// flattened into one.
#[tokio::test]
async fn an_upstream_refusal_inside_a_frege_200_is_surfaced_separately() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(invoke_body(403, r#"{"error":"account suspended"}"#)),
        )
        .mount(&server)
        .await;

    let result = client(&server)
        .invoke(PROJECT_ID, "list_orders")
        .send()
        .await
        .expect("Frege accepted the call");

    assert_eq!(result.status_code, 403);
    assert!(!result.is_success());
    assert!(result.json().is_some());

    let err = result
        .error_for_upstream_status()
        .expect_err("opting in turns it into an error");
    assert!(err.api().is_none(), "this is not a Frege API error");
    assert_eq!(err.upstream().expect("upstream result").status_code, 403);
}

#[tokio::test]
async fn acting_as_a_customer_sends_the_client_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/list_orders/invoke"))
        .and(body_json(json!({
            "arguments": {"status": "filled"},
            "client_id": 4711,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(invoke_body(200, "[]")))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .invoke(PROJECT_ID, "list_orders")
        .arg("status", "filled")
        .as_customer(4711)
        .send()
        .await
        .expect("invoke succeeds");
}

/// An omitted argument means "use the upstream default"; a null usually does
/// not, so nulls are dropped instead of sent.
#[tokio::test]
async fn null_arguments_are_dropped() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(json!({"arguments": {"symbol": "AAPL"}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(invoke_body(200, "[]")))
        .expect(1)
        .mount(&server)
        .await;

    let none: Option<&str> = None;
    client(&server)
        .invoke(PROJECT_ID, "list_orders")
        .arg("symbol", "AAPL")
        .arg("status", none)
        .maybe_arg("since", none)
        .send()
        .await
        .expect("invoke succeeds");
}

#[tokio::test]
async fn arguments_can_be_supplied_in_one_go() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_json(
            json!({"arguments": {"symbol": "AAPL", "quantity": 10}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(invoke_body(200, "{}")))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .invoke(PROJECT_ID, "place_order")
        .arguments(json!({"symbol": "AAPL", "quantity": 10, "note": null}))
        .send()
        .await
        .expect("invoke succeeds");
}

#[tokio::test]
async fn arguments_that_are_not_an_object_are_refused_before_any_call() {
    let server = MockServer::start().await;

    let err = client(&server)
        .invoke(PROJECT_ID, "place_order")
        .arguments(json!([1, 2, 3]))
        .send()
        .await
        .expect_err("an array is not a valid argument map");

    assert!(matches!(err, frege::Error::InvalidArguments(_)), "{err:?}");
    assert_eq!(common::request_count(&server).await, 0);
}

/// Fanning one call out per customer is the whole point of the crate, so the
/// future `send` returns must be `'static`. Borrowing the client would make this
/// fail to compile, which is exactly what happened before.
#[tokio::test]
async fn a_call_can_be_spawned_for_every_customer_at_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/list_orders/invoke"))
        .respond_with(ResponseTemplate::new(200).set_body_json(invoke_body(200, "[]")))
        .mount(&server)
        .await;

    let frege = client(&server);
    let mut calls = tokio::task::JoinSet::new();
    for customer in [4711, 4712, 4713] {
        calls.spawn(
            frege
                .invoke(PROJECT_ID, "list_orders")
                .as_customer(customer)
                .send(),
        );
    }

    let mut answered = 0;
    while let Some(finished) = calls.join_next().await {
        let result = finished
            .expect("the task did not panic")
            .expect("invoke succeeds");
        assert_eq!(result.status_code, 200);
        answered += 1;
    }
    assert_eq!(answered, 3);

    // And the builder outlives the borrow, so it can be held in a struct too.
    let held = frege
        .invoke(PROJECT_ID, "list_orders")
        .arg("status", "filled");
    drop(frege);
    held.send().await.expect("invoke succeeds");
}

/// A 204 or an empty-bodied upstream answer comes back from a Go backend as
/// `null`, not as a missing key. Losing the whole response over it would throw
/// away the status code that did arrive.
#[tokio::test]
async fn a_null_body_from_the_upstream_is_not_a_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "tool_name": "archive_order",
                "method": "DELETE",
                "url": "https://api.broker.example/v1/orders/9",
                "status_code": 204,
                "body": null,
            }
        })))
        .mount(&server)
        .await;

    let result = client(&server)
        .invoke(PROJECT_ID, "archive_order")
        .send()
        .await
        .expect("a 204 upstream is an ordinary answer");

    assert_eq!(result.status_code, 204);
    assert!(result.is_success());
    assert_eq!(result.body, "");
    assert!(result.json().is_none());
}

/// Escaping keeps `../..` inside the path segment it was given. An empty, `.` or
/// `..` name is different: the URL parser resolves those away afterwards, so the
/// call would land on an endpoint the caller never named.
#[tokio::test]
async fn a_tool_name_that_would_rewrite_the_url_is_refused_before_any_call() {
    let server = MockServer::start().await;

    for hostile in ["", ".", ".."] {
        let err = client(&server)
            .invoke(PROJECT_ID, hostile)
            .send()
            .await
            .expect_err("refused");
        assert!(
            matches!(err, frege::Error::Config(_)),
            "{hostile:?}: {err:?}"
        );
    }

    let err = client(&server)
        .cancel_task(PROJECT_ID, "..")
        .await
        .expect_err("refused");
    assert!(matches!(err, frege::Error::Config(_)), "{err:?}");

    assert_eq!(common::request_count(&server).await, 0);
}

#[tokio::test]
async fn tool_names_are_escaped_into_the_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/list%20orders/invoke"))
        .respond_with(ResponseTemplate::new(200).set_body_json(invoke_body(200, "{}")))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .invoke(PROJECT_ID, "list orders")
        .send()
        .await
        .expect("invoke succeeds");
}
