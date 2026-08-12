//! Listing a project's tools.

mod common;

use common::{client, PROJECT_ID};
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn operations() -> serde_json::Value {
    json!({
        "data": [
            {
                "id": "getAccountProfile",
                "tool_name": "get_account_profile",
                "method": "GET",
                "path": "/v1/profile",
                "summary": "The signed-in customer's account",
                "description": "",
                "tags": ["account"],
                "input_schema": {"type": "object", "properties": {}},
            },
            {
                "id": "listOrders",
                "tool_name": "list_orders",
                "method": "GET",
                "path": "/v1/orders",
                "summary": "Orders, newest first",
                "description": "",
                "tags": ["trading"],
                "input_schema": {
                    "type": "object",
                    "properties": {"status": {"type": "string"}},
                },
            }
        ]
    })
}

#[tokio::test]
async fn lists_every_tool_with_its_input_schema() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/operations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(operations()))
        .expect(1)
        .mount(&server)
        .await;

    let tools = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect("lists tools");

    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].tool_name, "get_account_profile");
    assert_eq!(tools[1].tags, vec!["trading"]);
    assert_eq!(tools[1].input_schema["type"], "object");
}

#[tokio::test]
async fn paging_sends_limit_and_offset() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/operations"))
        .and(query_param("limit", "100"))
        .and(query_param("offset", "200"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(1)
        .mount(&server)
        .await;

    let page = client(&server)
        .list_operations_page(PROJECT_ID, 100, 200)
        .await
        .expect("lists a page");

    // A page shorter than the limit is the last one.
    assert!(page.is_empty());
}

/// `list_operations` promises every tool. The endpoint reports no total, so the
/// only way to keep that promise on a spec bigger than one page is to read on
/// until a page comes back short.
#[tokio::test]
async fn listing_every_tool_reads_past_the_first_page() {
    let server = MockServer::start().await;

    let full: Vec<serde_json::Value> = (0..500)
        .map(|n| json!({"tool_name": format!("tool_{n}"), "method": "GET", "path": "/x"}))
        .collect();

    Mock::given(method("GET"))
        .and(path("/v1/projects/3/operations"))
        .and(query_param("offset", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": full})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/projects/3/operations"))
        .and(query_param("offset", "500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"tool_name": "tool_500", "method": "GET", "path": "/x"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let tools = client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect("lists every tool");

    assert_eq!(tools.len(), 501);
    assert_eq!(tools[500].tool_name, "tool_500");
}

#[tokio::test]
async fn a_project_with_no_spec_yet_lists_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&server)
        .await;

    assert!(client(&server)
        .list_operations(PROJECT_ID)
        .await
        .expect("lists")
        .is_empty());
}
