use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_server_management::management_envelopes::{
    FacetListResponse, ListResponse, ProblemDetail,
};
use betterlite_server_ops::public_endpoints::model_hub::{
    legacy_model_hub_routes, v1_model_hub_routes,
};
use serde::Deserialize;
use tower::ServiceExt as _;

use super::support::{catalog, check, group, health, names, state};

#[derive(Deserialize)]
struct Row {
    model_group: String,
    health_status: Option<String>,
}

#[derive(Deserialize)]
struct ValidationBody {
    detail: Vec<ValidationEntry>,
}

#[derive(Deserialize)]
struct ValidationEntry {
    r#type: String,
    loc: Vec<String>,
    msg: String,
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "testserver")
        .body(Body::empty())
        .expect("the request builds")
}

async fn answer(application: Router, path: &str) -> (StatusCode, String, String) {
    let response = application
        .oneshot(get(path))
        .await
        .expect("the route answers");
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the body is UTF-8");
    (status, content_type, text)
}

#[tokio::test]
async fn legacy_route_serves_the_published_groups() {
    let app = legacy_model_hub_routes(state(
        Some(catalog(&[("a", Some(group("a"))), ("b", Some(group("b")))])),
        Some(names(&["b", "a"])),
        Some(health(&[check("a", "healthy")])),
    ));
    let (status, content_type, text) = answer(app, "/public/model_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/json");
    let rows: Vec<Row> = serde_json::from_str(&text).expect("the rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].model_group, "b");
    assert_eq!(rows[1].model_group, "a");
    assert_eq!(rows[1].health_status.as_deref(), Some("healthy"));
}

#[tokio::test]
async fn legacy_route_serves_the_exception_body_without_a_router() {
    let app = legacy_model_hub_routes(state(None, Some(names(&["a"])), None));
    let (status, content_type, text) = answer(app, "/public/model_hub").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(content_type, "application/json");
    assert_eq!(text, r#"{"detail":"No models configured on proxy"}"#);
}

#[tokio::test]
async fn v1_list_serves_the_default_page() {
    let app = v1_model_hub_routes(state(
        Some(catalog(&[("a", Some(group("a"))), ("b", Some(group("b")))])),
        Some(names(&["b", "a"])),
        None,
    ));
    let (status, content_type, text) = answer(app, "/public/v1/model_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/json");
    let listed: ListResponse<Row> = serde_json::from_str(&text).expect("the page");
    assert_eq!(listed.data.len(), 2);
    assert_eq!(listed.data[0].model_group, "a");
    assert_eq!(listed.meta.total_count, 2);
    assert_eq!(listed.links.self_link, "/public/v1/model_hub?page=1");
}

#[tokio::test]
async fn v1_list_serves_filters_sort_and_search() {
    let zulu = ModelGroupInfo {
        providers: names(&["openai"]),
        input_cost_per_token: Some(rust_decimal::Decimal::new(2, 5)),
        ..group("gpt-zulu")
    };
    let alpha = ModelGroupInfo {
        providers: names(&["openai"]),
        input_cost_per_token: Some(rust_decimal::Decimal::new(5, 6)),
        ..group("gpt-alpha")
    };
    let unnamed = ModelGroupInfo {
        providers: names(&["openai"]),
        ..group("o1-mini")
    };
    let foreign = ModelGroupInfo {
        providers: names(&["anthropic"]),
        ..group("gpt-beta")
    };
    let embedded = ModelGroupInfo {
        providers: names(&["openai"]),
        mode: Some(String::from("embedding")),
        ..group("gpt-embed")
    };
    let app = v1_model_hub_routes(state(
        Some(catalog(&[
            ("gpt-zulu", Some(zulu)),
            ("gpt-alpha", Some(alpha)),
            ("o1-mini", Some(unnamed)),
            ("gpt-beta", Some(foreign)),
            ("gpt-embed", Some(embedded)),
        ])),
        Some(names(&[
            "gpt-zulu",
            "gpt-alpha",
            "o1-mini",
            "gpt-beta",
            "gpt-embed",
        ])),
        None,
    ));
    let path = "/public/v1/model_hub?q=gpt&filter%5Bproviders%5D%5Bcontains%5D=open\
                &filter%5Bmode%5D%5Bin%5D=chat&sort=-input_cost_per_token";
    let (status, _content_type, text) = answer(app, path).await;
    assert_eq!(status, StatusCode::OK);
    let listed: ListResponse<Row> = serde_json::from_str(&text).expect("the page");
    let listed_names: Vec<&str> = listed
        .data
        .iter()
        .map(|entry| entry.model_group.as_str())
        .collect();
    assert_eq!(listed_names, ["gpt-zulu", "gpt-alpha"]);
}

#[tokio::test]
async fn v1_list_answers_a_problem_without_a_router() {
    let app = v1_model_hub_routes(state(None, None, None));
    let (status, content_type, text) = answer(app, "/public/v1/model_hub").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(content_type, "application/problem+json");
    let problem: ProblemDetail = serde_json::from_str(&text).expect("the problem");
    assert_eq!(problem.r#type, "urn:litellm:error:no-llm-router");
}

#[tokio::test]
async fn v1_facet_serves_the_distinct_providers() {
    let openai = ModelGroupInfo {
        providers: names(&["openai"]),
        ..group("gpt-4o")
    };
    let anthropic = ModelGroupInfo {
        providers: names(&["anthropic"]),
        ..group("claude-3")
    };
    let app = v1_model_hub_routes(state(
        Some(catalog(&[
            ("gpt-4o", Some(openai)),
            ("claude-3", Some(anthropic)),
        ])),
        Some(names(&["gpt-4o", "claude-3"])),
        None,
    ));
    let (status, _content_type, text) = answer(app, "/public/v1/model_hub/providers").await;
    assert_eq!(status, StatusCode::OK);
    let facet: FacetListResponse = serde_json::from_str(&text).expect("the facet");
    assert_eq!(facet.data, names(&["anthropic", "openai"]));
}

#[tokio::test]
async fn v1_facet_serves_the_modes_of_a_filtered_list() {
    let chat = ModelGroupInfo {
        mode: Some(String::from("chat")),
        ..group("a")
    };
    let embedding = ModelGroupInfo {
        mode: Some(String::from("embedding")),
        ..group("b")
    };
    let app = v1_model_hub_routes(state(
        Some(catalog(&[("a", Some(chat)), ("b", Some(embedding))])),
        Some(names(&["a", "b"])),
        None,
    ));
    let path = "/public/v1/model_hub/modes?filter%5Bmode%5D%5Bin%5D=embedding";
    let (status, _content_type, text) = answer(app, path).await;
    assert_eq!(status, StatusCode::OK);
    let facet: FacetListResponse = serde_json::from_str(&text).expect("the facet");
    assert_eq!(facet.data, names(&["embedding"]));
}

#[tokio::test]
async fn v1_facet_answers_an_unknown_name_with_the_validation_body() {
    let app = v1_model_hub_routes(state(None, None, None));
    let (status, content_type, text) = answer(app, "/public/v1/model_hub/bogus").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(content_type, "application/json");
    assert_eq!(
        text,
        r#"{"detail":[{"type":"literal_error","loc":["path","facet"],"msg":"Input should be 'providers', 'modes' or 'features'"}]}"#
    );
    let body: ValidationBody = serde_json::from_str(&text).expect("the validation body");
    assert_eq!(body.detail[0].r#type, "literal_error");
    assert_eq!(body.detail[0].loc, ["path", "facet"]);
    assert_eq!(
        body.detail[0].msg,
        "Input should be 'providers', 'modes' or 'features'"
    );
}

#[tokio::test]
async fn v1_facet_answers_a_problem_without_a_router() {
    let app = v1_model_hub_routes(state(None, None, None));
    let (status, content_type, text) = answer(app, "/public/v1/model_hub/providers").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(content_type, "application/problem+json");
    let problem: ProblemDetail = serde_json::from_str(&text).expect("the problem");
    assert_eq!(problem.detail, "No models configured on proxy");
}
