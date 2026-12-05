#![cfg(test)]
mod fixture;
use self::fixture::{clients, request, server};
use super::{ClientFactory as _, Connection as _};
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::request_context::McpContext;
use url::Url;

#[tokio::test]
async fn live_calls_raise_errors() {
    let mut server = server();
    server.fields.url = Some("not a url".to_owned());
    let clients = clients();
    let mut client = clients
        .create(&mut request(&server), &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(
        client.fingerprint().unwrap(),
        "01622e63e166de2609c27fa348949cc51776c58028612bf324aa39e34c0be0f8"
    );
    client.list_prompts().await.unwrap_err();
    client.list_resources().await.unwrap_err();
    client.list_templates().await.unwrap_err();
    client
        .get_prompt(GetPromptRequestParams::default())
        .await
        .unwrap_err();
    client
        .read_resource(Url::parse("file:///r").unwrap())
        .await
        .unwrap_err();
    clients.tasks.close();
    clients.tasks.wait().await;
}
#[test]
fn live_stdio_gate() {
    let mut server = server();
    let clients = clients();
    assert!(!clients.skip_blocked_stdio(&server, "prompt"));
    server.fields.transport = MCPTransport::Stdio;
    assert!(clients.skip_blocked_stdio(&server, "resource"));
}
