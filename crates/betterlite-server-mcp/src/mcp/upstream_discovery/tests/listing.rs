#![cfg(test)]
use super::super::Discovery;
use super::support::{Failure, Fake, capture, manager, request, server};
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_mcp::{request_context::McpContext, server_record::MCPServer};
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use tracing::instrument::WithSubscriber as _;
use url::Url;

#[derive(Clone, Copy)]
enum Kind {
    Prompt,
    Resource,
    Template,
}
async fn names(
    manager: &Discovery<Fake>,
    server: &MCPServer,
    kind: Kind,
    prefix: bool,
) -> Vec<String> {
    let request = request(server, &[]);
    let mut context = McpContext::default();
    match kind {
        Kind::Prompt => manager
            .list_prompts(request, &mut context, prefix)
            .await
            .into_iter()
            .map(|item| item.name)
            .collect(),
        Kind::Resource => manager
            .list_resources(request, &mut context, prefix)
            .await
            .into_iter()
            .map(|item| item.name)
            .collect(),
        Kind::Template => manager
            .list_templates(request, &mut context, prefix)
            .await
            .into_iter()
            .map(|item| item.name)
            .collect(),
    }
}
#[rstest]
#[case::prompt(Kind::Prompt)]
#[case::resource(Kind::Resource)]
#[case::template(Kind::Template)]
#[tokio::test]
async fn listings_prefix_fresh_copies(#[case] kind: Kind) {
    let manager = manager(Failure::None);
    let server = server("");
    assert_eq!(
        names(&manager, &server, kind, true).await,
        ["My_Server-item"]
    );
    assert_eq!(
        names(&manager, &server, kind, true).await,
        ["My_Server-item"]
    );
    assert_eq!(names(&manager, &server, kind, false).await, ["item"]);
    assert_eq!(manager.clients.calls.load(Ordering::SeqCst), 1);
}
#[rstest]
#[case::create(Failure::Create)]
#[case::fingerprint(Failure::Fingerprint)]
#[case::call(Failure::Call)]
#[tokio::test]
async fn listing_errors_are_empty(#[case] failure: Failure) {
    let manager = manager(failure);
    let server = server("");
    let (dispatch, logs) = capture();
    async {
        assert!(
            names(&manager, &server, Kind::Prompt, true)
                .await
                .is_empty()
        );
        assert!(
            names(&manager, &server, Kind::Resource, true)
                .await
                .is_empty()
        );
        assert!(
            names(&manager, &server, Kind::Template, true)
                .await
                .is_empty()
        );
    }
    .with_subscriber(dispatch)
    .await;
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("Failed to get prompts from server sample:"));
    assert!(text.contains("Failed to get resources from server sample:"));
    assert!(text.contains("Failed to get resource_templates from server sample:"));
}
#[tokio::test]
async fn blocked_listings_skip_client() {
    let manager = manager(Failure::None);
    let mut server = server("");
    server.fields.url = None;
    assert!(
        names(&manager, &server, Kind::Prompt, true)
            .await
            .is_empty()
    );
    assert!(
        names(&manager, &server, Kind::Resource, true)
            .await
            .is_empty()
    );
    assert!(
        names(&manager, &server, Kind::Template, true)
            .await
            .is_empty()
    );
    assert_eq!(manager.clients.calls.load(Ordering::SeqCst), 0);
    let observed = manager.clients.observed.lock().unwrap();
    assert_eq!(
        *observed,
        [
            ("kind".to_owned(), "prompt".to_owned()),
            ("kind".to_owned(), "resource".to_owned()),
            ("kind".to_owned(), "resource template".to_owned())
        ]
    );
}
#[tokio::test]
async fn raw_headers_win() {
    let manager = manager(Failure::None);
    let server = server(r#", "static_headers":{"token":"${SECRET}"}"#);
    let mut listing = request(&server, &[]);
    listing
        .extra_headers
        .insert("token".to_owned(), SecretString::from("overridden"));
    listing
        .extra_headers
        .insert("extra".to_owned(), SecretString::from("kept"));
    manager
        .list_prompts(listing, &mut McpContext::default(), false)
        .await;
    let (dispatch, logs) = capture();
    detail_calls(&manager, &server)
        .with_subscriber(dispatch)
        .await;
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("get_prompt_from_server for sample..."));
    assert!(text.contains("read_resource_from_server for sample..."));
    let observed = manager.clients.observed.lock().unwrap();
    assert_eq!(
        observed
            .iter()
            .filter(|(name, value)| name == "token" && value == "${SECRET}")
            .count(),
        3
    );
    assert!(observed.contains(&("extra".to_owned(), "kept".to_owned())));
    assert!(observed.contains(&("prompt".to_owned(), "exact".to_owned())));
    assert!(observed.contains(&("argument".to_owned(), "value".to_owned())));
    assert!(observed.contains(&("uri".to_owned(), "file:///r".to_owned())));
    drop(observed);
}
async fn detail_calls(manager: &Discovery<Fake>, server: &MCPServer) {
    let mut context = McpContext::default();
    let params = GetPromptRequestParams {
        name: "exact".to_owned(),
        arguments: Some(BTreeMap::from([(
            "argument".to_owned(),
            "value".to_owned(),
        )])),
    };
    let prompt = manager
        .get_prompt(request(server, &[]), &mut context, params)
        .await
        .unwrap();
    assert_eq!(prompt.description.as_deref(), Some("result"));
    let read = manager
        .read_resource(
            request(server, &[]),
            &mut context,
            Url::parse("file:///r").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read.contents[0].text.as_deref(), Some("read"));
}
#[rstest]
#[case::create(Failure::Create)]
#[case::call(Failure::Call)]
#[tokio::test]
async fn detail_errors_propagate(#[case] failure: Failure) {
    let manager = manager(failure);
    let server = server("");
    let mut context = McpContext::default();
    manager
        .get_prompt(
            request(&server, &[]),
            &mut context,
            GetPromptRequestParams::default(),
        )
        .await
        .unwrap_err();
    manager
        .read_resource(
            request(&server, &[]),
            &mut context,
            Url::parse("file:///r").unwrap(),
        )
        .await
        .unwrap_err();
}

use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport};
#[rstest]
#[case::stdio(false)]
#[case::obo(true)]
#[tokio::test]
async fn caller_credentials_reach_client(#[case] obo: bool) {
    let manager = manager(Failure::None);
    let mut server = server("");
    if obo {
        server.fields.auth_type = Some(MCPAuth::Oauth2TokenExchange);
    } else {
        server.fields.transport = MCPTransport::Stdio;
        server.fields.env = Some(BTreeMap::from([(
            "TOKEN".to_owned(),
            "${X-Token}".to_owned(),
        )]));
    }
    let header = if obo { "authorization" } else { "x-token" };
    let first = [(header.to_owned(), SecretString::from("Bearer one"))];
    let second = [(header.to_owned(), SecretString::from("Bearer two"))];
    let mut context = McpContext::default();
    manager
        .list_prompts(request(&server, &first), &mut context, false)
        .await;
    manager
        .list_prompts(request(&server, &second), &mut context, false)
        .await;
    assert_eq!(manager.clients.calls.load(Ordering::SeqCst), 2);
    let observed = manager.clients.observed.lock().unwrap();
    let expected = if obo {
        ("subject".to_owned(), "one".to_owned())
    } else {
        ("env/TOKEN".to_owned(), "Bearer one".to_owned())
    };
    assert!(observed.contains(&expected));
    drop(observed);
}
