#![cfg(test)]

use axum::http::StatusCode;

use self::support::{Fixture, SERVER_ONE, admin, call, get_anonymous, get_for};

pub(crate) mod support;

#[tokio::test]
async fn all_nine_routes_answer_under_the_v1_mcp_prefix() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE).view_all();
    let caller = admin();
    let tools = call(fixture.router(), get_for("/v1/mcp/tools", &caller)).await;
    assert_eq!(tools.status(), StatusCode::OK);
    let access_groups = call(fixture.router(), get_for("/v1/mcp/access_groups", &caller)).await;
    assert_eq!(access_groups.status(), StatusCode::OK);
    let client_ip = call(
        fixture.router(),
        get_for("/v1/mcp/network/client-ip", &caller),
    )
    .await;
    assert_eq!(client_ip.status(), StatusCode::OK);
    let registry = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    assert_eq!(registry.status(), StatusCode::OK);
    let list = call(fixture.router(), get_for("/v1/mcp/server", &caller)).await;
    assert_eq!(list.status(), StatusCode::OK);
    let health = call(fixture.router(), get_for("/v1/mcp/server/health", &caller)).await;
    assert_eq!(health.status(), StatusCode::OK);
    let detail = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &caller),
    )
    .await;
    assert_eq!(detail.status(), StatusCode::OK);
    let discover = call(fixture.router(), get_for("/v1/mcp/discover", &caller)).await;
    assert_eq!(discover.status(), StatusCode::OK);
    let openapi = call(
        fixture.router(),
        get_for("/v1/mcp/openapi-registry", &caller),
    )
    .await;
    assert_eq!(openapi.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_health_path_never_falls_into_the_server_id_handler() {
    let fixture = Fixture::new().without_database();
    let reply = call(fixture.router(), get_for("/v1/mcp/server/health", &admin())).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text(), "[]");
}

#[tokio::test]
async fn the_server_id_path_answers_the_database_refusal_without_one() {
    let fixture = Fixture::new().without_database();
    let reply = call(
        fixture.router(),
        get_for("/v1/mcp/server/test-srv-1", &admin()),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.object_error(),
        "Database not connected. Connect a database to your proxy"
    );
}

#[tokio::test]
async fn a_key_without_a_role_prints_none_in_the_admin_refusal() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/discover")).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        reply.object_error(),
        "Only proxy admins can access MCP discovery. Your role=None"
    );
}
