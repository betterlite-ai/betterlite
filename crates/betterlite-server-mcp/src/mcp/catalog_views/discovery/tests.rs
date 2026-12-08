#![cfg(test)]

use axum::http::StatusCode;

use super::super::tests::support::{Fixture, admin, call, get_for, user};
use super::{DiscoveryCatalog, DiscoveryResponse};

const CATALOG: &str = r#"{"servers":[
  {"name":"alpha","title":"Alpha Tool","description":"first thing","icon_url":"https://icons.test/alpha","category":"Beta","registry_url":"https://registry.test/alpha","transport":"http","url":"https://alpha.test/mcp","env_vars":[]},
  {"name":"beta","title":"Beta Tool","description":"second thing","icon_url":"https://icons.test/beta","transport":"stdio","command":"run-beta","args":["--flag"],"env_vars":[{"name":"TOKEN","description":"the token","secret":true}]},
  {"name":"gamma","title":"Gamma Tool","description":"third thing","icon_url":"https://icons.test/gamma","category":"Alpha","transport":"http","url":"https://gamma.test/mcp","env_vars":[]}
]}"#;

fn fixture() -> Fixture {
    Fixture::new().with_discovery(DiscoveryCatalog::parse(CATALOG))
}

fn names(response: &DiscoveryResponse) -> Vec<&str> {
    response
        .servers
        .iter()
        .map(|server| server.name.as_str())
        .collect()
}

#[tokio::test]
async fn a_query_matches_name_title_and_description_case_insensitively() {
    let fixture = fixture();
    let caller = admin();
    let by_name = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=ALPHA", &caller),
    )
    .await;
    assert_eq!(by_name.status(), StatusCode::OK);
    assert_eq!(names(&by_name.json()), ["alpha"]);

    let by_title = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=TOOL", &caller),
    )
    .await;
    assert_eq!(names(&by_title.json()), ["alpha", "beta", "gamma"]);

    let by_description = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=SECOND", &caller),
    )
    .await;
    assert_eq!(names(&by_description.json()), ["beta"]);
}

#[tokio::test]
async fn an_empty_query_and_an_empty_category_match_every_server_in_file_order() {
    let fixture = fixture();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=&category=", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(names(&reply.json()), ["alpha", "beta", "gamma"]);
}

#[tokio::test]
async fn a_category_filter_is_exact_and_a_missing_category_never_matches() {
    let fixture = fixture();
    let caller = admin();
    let exact = call(
        fixture.router(),
        get_for("/v1/mcp/discover?category=Beta", &caller),
    )
    .await;
    assert_eq!(names(&exact.json()), ["alpha"]);

    let wrong_case = call(
        fixture.router(),
        get_for("/v1/mcp/discover?category=beta", &caller),
    )
    .await;
    assert!(names(&wrong_case.json()).is_empty());

    let other = call(
        fixture.router(),
        get_for("/v1/mcp/discover?category=Other", &caller),
    )
    .await;
    assert!(names(&other.json()).is_empty());
}

#[tokio::test]
async fn the_last_repeated_filter_value_wins() {
    let fixture = fixture();
    let caller = admin();
    let repeated_query = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=alpha&query=second", &caller),
    )
    .await;
    assert_eq!(names(&repeated_query.json()), ["beta"]);

    let repeated_category = call(
        fixture.router(),
        get_for("/v1/mcp/discover?category=Beta&category=Alpha", &caller),
    )
    .await;
    assert_eq!(names(&repeated_category.json()), ["gamma"]);
}

#[tokio::test]
async fn categories_are_sorted_and_absent_categories_read_as_other() {
    let fixture = fixture();
    let reply = call(fixture.router(), get_for("/v1/mcp/discover", &admin())).await;
    let response: DiscoveryResponse = reply.json();
    assert_eq!(response.categories, ["Alpha", "Beta", "Other"]);
    assert_eq!(names(&response), ["alpha", "beta", "gamma"]);
}

#[tokio::test]
async fn a_filtered_server_omits_the_transport_fields_it_does_not_use() {
    let fixture = fixture();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=alpha", &admin()),
    )
    .await;
    let text = reply.text();
    assert!(text.contains("\"url\":\"https://alpha.test/mcp\""));
    assert!(!text.contains("\"command\""));
    assert!(!text.contains("\"args\""));
}

#[tokio::test]
async fn a_stdio_server_keeps_its_command_and_arguments() {
    let fixture = fixture();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/discover?query=beta", &admin()),
    )
    .await;
    let response: DiscoveryResponse = reply.json();
    let server = &response.servers[0];
    assert_eq!(server.command.as_deref(), Some("run-beta"));
    let args = server
        .args
        .as_deref()
        .expect("the stdio server has arguments");
    assert_eq!(args, ["--flag"]);
    assert_eq!(server.env_vars.len(), 1);
    assert_eq!(server.env_vars[0].name, "TOKEN");
    assert!(server.env_vars[0].secret);
    assert!(server.url.is_none());
}

#[tokio::test]
async fn the_default_catalog_is_the_embedded_one() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), get_for("/v1/mcp/discover", &admin())).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let response: DiscoveryResponse = reply.json();
    let embedded = DiscoveryCatalog::default();
    assert_eq!(response.servers.len(), embedded.servers.len());
    assert!(!response.servers.is_empty());
    assert!(
        response
            .categories
            .contains(&String::from("Developer Tools"))
    );
}

#[tokio::test]
async fn discovery_refuses_a_key_without_admin_view() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), get_for("/v1/mcp/discover", &user())).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.object_error(),
        "Only proxy admins can access MCP discovery. Your role=None"
    );
}

#[tokio::test]
async fn the_openapi_registry_refuses_a_key_without_admin_view() {
    let fixture = Fixture::new();
    let refused = call(
        fixture.router(),
        get_for("/v1/mcp/openapi-registry", &user()),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        refused.object_error(),
        "Only proxy admins can access the OpenAPI registry. Your role=None"
    );
    let allowed = call(
        fixture.router(),
        get_for("/v1/mcp/openapi-registry", &admin()),
    )
    .await;
    assert_eq!(allowed.status(), StatusCode::OK);
    assert!(allowed.text().contains("\"apis\""));
}
