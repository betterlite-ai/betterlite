#![cfg(test)]

use super::support::{DiscoveryRecord, clients, record, request};
use crate::mcp::upstream_client::callbacks::LegacyCallbacks;
use crate::mcp::upstream_client::ports::CallbackFactory as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::client::sdk_runtime::handler::{
    ElicitationRequest, SamplingRequest, ServerRequestHandlers,
};
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::request_context::elicitation::{
    DownstreamElicitSession, ElicitAction, ElicitRequestParams, ElicitResult,
};
use betterlite_mcp::request_context::legacy_callbacks::{
    CallerCapture, CapturedElicitation, SamplingCall, SamplingHandler,
};
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use rmcp::model::{ElicitationAction, ErrorData};
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Sampling {
    seen: Arc<Mutex<Vec<CallerCapture<UserAPIKeyAuth>>>>,
}
impl SamplingHandler<UserAPIKeyAuth> for Sampling {
    type Context = ();
    type Params = SamplingRequest;
    type Response = Result<SamplingResponse, ErrorData>;
    fn handle<'handler, 'call>(
        &'handler self,
        call: SamplingCall<'call, UserAPIKeyAuth, (), SamplingRequest>,
    ) -> impl Future<Output = Self::Response> + Send + 'handler + 'call {
        self.seen.lock().unwrap().push(call.caller.clone());
        ready(Err(ErrorData::invalid_request(
            "sampling reached caller",
            None,
        )))
    }
}
struct Downstream;
impl DownstreamElicitSession for Downstream {
    type Error = Infallible;
    fn elicit(
        &self,
        _params: &ElicitRequestParams,
    ) -> impl Future<Output = Result<ElicitResult, Self::Error>> + Send {
        ready(Ok(ElicitResult {
            action: ElicitAction::Accept,
            content: None,
            meta: None,
        }))
    }
}

#[tokio::test]
async fn callbacks_capture_caller_and_relay_elicitation() {
    let server = record(r#","allow_sampling":true,"allow_elicitation":true"#);
    let sampling = Sampling::default();
    let seen = Arc::clone(&sampling.seen);
    let mut manager = clients(&server);
    manager.services.callbacks = Box::new(LegacyCallbacks {
        sampling,
        elicitation: Arc::new(CapturedElicitation {
            session: Some(Downstream),
            capabilities: None,
        }),
    });
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let raw = [("X-Test".to_owned(), SecretString::from("captured"))];
    let mut input = request(&server);
    input.caller.auth = Some(&principal);
    input.caller.raw_headers = &raw;
    input.caller.client_ip = Some("127.0.0.1");
    let prepared = manager
        .create_client(&mut input, &mut McpContext::default())
        .await
        .unwrap();
    let capabilities = prepared.settings.callbacks.capabilities();
    assert!(capabilities.sampling);
    assert!(capabilities.elicitation);
    assert_callbacks(prepared.settings.handlers).await;
    let caller = seen.lock().unwrap().pop().unwrap();
    assert!(caller.user_api_key_auth.is_some());
    assert_eq!(caller.client_ip.as_deref(), Some("127.0.0.1"));
    assert_eq!(caller.raw_headers.as_ref().unwrap()["X-Test"], "captured");
}

#[tokio::test]
async fn callbacks_are_absent_when_disabled_and_decline_without_peer() {
    let server = record("");
    let mut manager = clients(&server);
    manager.services.callbacks = Box::new(LegacyCallbacks::<Sampling, Downstream> {
        sampling: Sampling::default(),
        elicitation: Arc::new(CapturedElicitation {
            session: None,
            capabilities: None,
        }),
    });
    let prepared = manager
        .create_client(&mut request(&server), &mut McpContext::default())
        .await
        .unwrap();
    assert!(prepared.settings.handlers.sampling.is_none());
    assert!(prepared.settings.handlers.elicitation.is_none());
    let mut enabled = server.clone();
    enabled.fields.allow_elicitation = true;
    manager.services.discovery = Box::new(DiscoveryRecord(enabled.clone()));
    let client = manager
        .create_client(&mut request(&enabled), &mut McpContext::default())
        .await
        .unwrap();
    let elicitation = serde_json::from_str::<ElicitationRequest>(
        r#"{"mode":"form","message":"value","requestedSchema":{"type":"object"}}"#,
    )
    .unwrap();
    let result = client
        .settings
        .handlers
        .elicitation
        .unwrap()
        .respond(elicitation)
        .await
        .unwrap();
    assert_eq!(result.action, ElicitationAction::Decline);
}

#[rstest]
#[case::url(
    r#"{"elicitation":{"url":{}}}"#,
    ElicitationAction::Accept,
    ElicitationAction::Decline
)]
#[case::form(
    r#"{"elicitation":{"form":{}}}"#,
    ElicitationAction::Decline,
    ElicitationAction::Accept
)]
#[case::both(
    r#"{"elicitation":{"url":{},"form":{}}}"#,
    ElicitationAction::Accept,
    ElicitationAction::Accept
)]
#[case::neither("{}", ElicitationAction::Decline, ElicitationAction::Decline)]
#[tokio::test]
async fn repeated_handlers_preserve_downstream_capabilities(
    #[case] capabilities: &str,
    #[case] url_action: ElicitationAction,
    #[case] form_action: ElicitationAction,
) {
    let factory = LegacyCallbacks {
        sampling: Sampling::default(),
        elicitation: Arc::new(CapturedElicitation {
            session: Some(Downstream),
            capabilities: Some(serde_json::from_str(capabilities).unwrap()),
        }),
    };
    let caller = CallerCapture {
        user_api_key_auth: None,
        raw_headers: None,
        client_ip: None,
    };
    let enabled = ClientCapabilities {
        sampling: false,
        elicitation: true,
    };
    let first = factory
        .handlers(caller.clone(), enabled)
        .elicitation
        .unwrap();
    let second = factory.handlers(caller, enabled).elicitation.unwrap();
    drop(factory);
    let url = first
        .respond(ElicitationRequest::Url {
            message: "login".to_owned(),
            url: "https://idp.test/".to_owned(),
            elicitation_id: None,
        })
        .await
        .unwrap();
    let form = second
        .respond(
            serde_json::from_str::<ElicitationRequest>(
                r#"{"mode":"form","message":"value","requestedSchema":{"type":"object"}}"#,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!((url.action, form.action), (url_action, form_action));
}

async fn assert_callbacks(handlers: ServerRequestHandlers) {
    let sampling_request =
        serde_json::from_str::<SamplingRequest>(r#"{"messages":[],"maxTokens":1}"#).unwrap();
    handlers
        .sampling
        .unwrap()
        .respond(sampling_request)
        .await
        .unwrap_err();
    let result = handlers
        .elicitation
        .unwrap()
        .respond(ElicitationRequest::Url {
            message: "login".to_owned(),
            url: "https://idp.test/".to_owned(),
            elicitation_id: Some("id".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(result.action, ElicitationAction::Accept);
    assert!(result.content.is_none());
}
