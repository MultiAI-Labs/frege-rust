//! Long-running calls: starting one, following it, giving up on it.

mod common;

use std::time::Duration;

use common::{client, request_count, PROJECT_ID};
use frege::TaskStatus;
use serde_json::json;
use wiremock::matchers::{body_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn task(status: &str, terminal: bool, result: Option<serde_json::Value>) -> serde_json::Value {
    json!({
        "data": {
            "task_id": "task_01",
            "status": status,
            "status_message": "calling the upstream",
            "tool_name": "generate_statement",
            "result": result,
            "poll_interval_ms": 10,
            "ttl_ms": 300000,
            "terminal": terminal,
            "created_at": "2026-08-12T09:00:00Z",
            "updated_at": "2026-08-12T09:00:01Z",
        }
    })
}

#[tokio::test]
async fn an_async_invoke_returns_a_task_handle() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tools/generate_statement/invoke"))
        .and(body_json(json!({"arguments": {}, "async": true})))
        .respond_with(ResponseTemplate::new(202).set_body_json(task("working", false, None)))
        .expect(1)
        .mount(&server)
        .await;

    let started = client(&server)
        .invoke(PROJECT_ID, "generate_statement")
        .send_as_task()
        .await
        .expect("accepted");

    assert_eq!(started.task_id, "task_01");
    assert_eq!(started.status, TaskStatus::Working);
    assert!(!started.is_terminal());
}

#[tokio::test]
async fn waiting_polls_until_the_task_is_terminal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/tasks/task_01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task("working", false, None)))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/tasks/task_01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task(
            "completed",
            true,
            Some(json!({
                "tool_name": "generate_statement",
                "method": "POST",
                "url": "https://api.broker.example/v1/statements",
                "status_code": 201,
                "body": "{\"statement_id\":\"st_9\"}",
            })),
        )))
        .with_priority(2)
        .mount(&server)
        .await;

    let done = client(&server)
        .wait_for_task(PROJECT_ID, "task_01", Duration::from_secs(5))
        .await
        .expect("the task finishes");

    assert_eq!(done.status, TaskStatus::Completed);
    assert!(done.is_terminal());
    assert_eq!(request_count(&server).await, 2);

    // A tool call's result is a ToolResult, JSON-string body and all.
    let result = done
        .tool_result()
        .expect("the result decodes")
        .expect("there is a result");
    assert_eq!(result.status_code, 201);
    assert_eq!(result.json().expect("json body")["statement_id"], "st_9");
}

/// `input_required` is not terminal, but nothing this client can send will move
/// it along, so waiting returns instead of burning the timeout.
#[tokio::test]
async fn waiting_stops_when_a_task_needs_a_human() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task("input_required", false, None)))
        .mount(&server)
        .await;

    let task = client(&server)
        .wait_for_task(PROJECT_ID, "task_01", Duration::from_secs(5))
        .await
        .expect("returns rather than waiting");

    assert_eq!(task.status, TaskStatus::InputRequired);
    assert_eq!(request_count(&server).await, 1);
}

/// The timeout has to outlast the client's 250ms polling floor, or the wait
/// returns on the very first check and never exercises the loop it is named for.
#[tokio::test]
async fn waiting_gives_up_and_leaves_the_task_running() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task("working", false, None)))
        .mount(&server)
        .await;

    let err = client(&server)
        .wait_for_task(PROJECT_ID, "task_01", Duration::from_millis(400))
        .await
        .expect_err("times out");

    match err {
        frege::Error::TaskTimeout {
            task_id,
            status,
            waited,
        } => {
            assert_eq!(task_id, "task_01");
            assert_eq!(status, TaskStatus::Working);
            assert!(waited >= Duration::from_millis(250), "{waited:?}");
        }
        other => panic!("expected a task timeout, got {other:?}"),
    }

    assert_eq!(
        request_count(&server).await,
        2,
        "one poll, one wait, one more poll"
    );
}

/// The server's own interval is honoured, but never below the client's floor: a
/// `poll_interval_ms` of 0 must not turn into a busy loop against the API.
#[tokio::test]
async fn polling_never_goes_faster_than_the_floor() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "task_id": "task_01",
                "status": "working",
                "poll_interval_ms": 0,
                "terminal": false,
            }
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(task("completed", true, None)))
        .with_priority(2)
        .mount(&server)
        .await;

    let started = std::time::Instant::now();
    let done = client(&server)
        .wait_for_task(PROJECT_ID, "task_01", Duration::from_secs(5))
        .await
        .expect("the task finishes");

    assert_eq!(done.status, TaskStatus::Completed);
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "polled again after {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_failed_task_carries_its_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/tasks/task_01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "task_id": "task_01",
                "status": "failed",
                "status_message": "the upstream refused the transfer",
                "error": {"code": -32603, "message": "the upstream refused the transfer"},
                "poll_interval_ms": 1000,
                "terminal": true,
                "created_at": "2026-08-12T09:00:00Z",
                "updated_at": "2026-08-12T09:00:05Z",
            }
        })))
        .mount(&server)
        .await;

    let task = client(&server)
        .get_task(PROJECT_ID, "task_01")
        .await
        .expect("reads the task");

    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(task.error.as_ref().expect("an error").code, -32603);
    assert!(task.tool_result().expect("no result to decode").is_none());
}

#[tokio::test]
async fn listing_tasks_passes_the_limit_through() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/tasks"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(1)
        .mount(&server)
        .await;

    let tasks = client(&server)
        .list_tasks(PROJECT_ID, Some(5))
        .await
        .expect("lists");

    assert!(tasks.is_empty());
}

#[tokio::test]
async fn cancelling_accepts_an_empty_204() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/3/tasks/task_01/cancel"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .cancel_task(PROJECT_ID, "task_01")
        .await
        .expect("cancel is recorded");
}
