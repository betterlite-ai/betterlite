#![cfg(test)]

use std::future::{Future, ready};

use betterlite_mcp::client::sdk_runtime::handler::ElicitationRequest;
use futures_util::future::join;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use rmcp::model::{
    ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction, ErrorData, Implementation,
    ProtocolVersion,
};
use rmcp::service::RequestContext;
use rmcp::{ClientHandler, RoleClient, ServerHandler, ServiceExt as _};
use rstest::rstest;
use tokio::io::duplex;

use super::handlers;
use crate::routes::tests::{empty_config, state_for};

struct Gateway;

impl ServerHandler for Gateway {}

struct Host(&'static str);

impl ClientHandler for Host {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            serde_json::from_str(self.0).unwrap(),
            Implementation::new("downstream", "1.0"),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<ElicitResult, ErrorData>> {
        let response = if let ElicitRequestParams::UrlElicitationParams {
            message,
            url,
            elicitation_id,
            ..
        } = request
        {
            assert_eq!(message, "login");
            assert_eq!(url, "https://idp.example.org");
            assert_eq!(elicitation_id, "signin");
            ElicitResult::new(ElicitationAction::Cancel)
        } else {
            let ElicitRequestParams::FormElicitationParams { message, .. } = request else {
                panic!("unexpected downstream request");
            };
            assert_eq!(message, "who");
            ElicitResult::new(ElicitationAction::Accept)
                .with_content(serde_json::from_str(r#"{"name":"Alice"}"#).unwrap())
        };
        ready(Ok(response))
    }
}

const FORM: &str = r#"{"mode":"form","message":"who","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}}}}"#;
const URL: &str =
    r#"{"mode":"url","message":"login","url":"https://idp.example.org","elicitationId":"signin"}"#;

#[rstest]
#[case::form(r#"{"elicitation":{"form":{}}}"#, FORM, ElicitationAction::Accept)]
#[case::url(r#"{"elicitation":{"url":{}}}"#, URL, ElicitationAction::Cancel)]
#[case::no_url(r#"{"elicitation":{"form":{}}}"#, URL, ElicitationAction::Decline)]
#[case::no_form(r#"{"elicitation":{"url":{}}}"#, FORM, ElicitationAction::Decline)]
#[case::not_negotiated("{}", FORM, ElicitationAction::Decline)]
#[tokio::test]
async fn captures_negotiated_peer(
    #[case] capabilities: &'static str,
    #[case] message: &str,
    #[case] expected: ElicitationAction,
) {
    let state = state_for(&empty_config());
    let (incoming, outgoing) = duplex(4096);
    let (serving, connected) =
        join(Gateway.serve(incoming), Host(capabilities).serve(outgoing)).await;
    let server = serving.unwrap();
    let client = connected.unwrap();
    let callbacks = handlers(&state, None)
        .with_context(Context::current_with_value(server.peer().clone()))
        .await;
    // The SDK runs the reply after the operation that built the upstream client left its scope.
    let request: ElicitationRequest = serde_json::from_str(message).unwrap();
    let answer = callbacks
        .elicitation
        .unwrap()
        .respond(request)
        .await
        .unwrap();
    assert_eq!(answer.action, expected);
    if expected == ElicitationAction::Accept {
        assert_eq!(answer.content.unwrap()["name"], "Alice");
    } else {
        assert!(answer.content.is_none());
    }
    server.cancel().await.unwrap();
    client.cancel().await.unwrap();
}
