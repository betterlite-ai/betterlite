use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::types::ProxyTrust;
use betterlite_guardrails::agent_365_tokens::poster::{
    Agent365Poster, Agent365PosterError, PostReply,
};
use betterlite_guardrails::agent_365_tokens::{Agent365Guardrail, Agent365Settings};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use http::{HeaderMap, StatusCode};
use secrecy::SecretString;

use super::super::agent_365::Agent365Hook;
use super::fixture::{apply_default, apply_once, serve};
use super::{GuardrailClasses, LiveGuardrail, caller, install, ports, runtime};
use crate::guardrail_dispatch::vendor_hook::VendorHook as _;

const ALICE: &str =
    r#"{"guardrail":"alice","mode":"pre_call","api_key":"alice-key","api_base":"BASE"}"#;
const ONYX: &str =
    r#"{"guardrail":"onyx","mode":"pre_call","api_key":"onyx-key","api_base":"BASE"}"#;
const OPENAI: &str = r#"{"guardrail":"openai_moderation","mode":"pre_call","api_key":"mod-key","api_base":"BASE/v1"}"#;
const NOMA: &str =
    r#"{"guardrail":"noma_v2","mode":"pre_call","api_key":"noma-key","api_base":"BASE"}"#;
const OVALIX: &str = r#"{"guardrail":"ovalix","mode":"pre_call","tracker_api_base":"BASE","tracker_api_key":"tracker-key","application_id":"scan-app","pre_checkpoint_id":"pre-1"}"#;
const RUBRIK: &str =
    r#"{"guardrail":"rubrik","mode":"pre_call","api_key":"rubrik-key","api_base":"BASE"}"#;
const MODERATION_CLEAN: &str = r#"{"id":"modr-1","model":"omni-moderation-latest","results":[{"flagged":false,"categories":{"violence":false},"category_scores":{"violence":0.01}}]}"#;
const MODERATION_FLAGGED: &str = r#"{"id":"modr-2","model":"omni-moderation-latest","results":[{"flagged":true,"categories":{"violence":true},"category_scores":{"violence":0.91}}]}"#;
const MCP_CALL: &str = r#"{"incoming_bearer_token":"header.payload.signature","litellm_call_id":"call-1","mcp_server_name":"weather","mcp_tool_name":"get_weather"}"#;
const TOKEN_REPLY: &str = r#"{"access_token":"obo-token","expires_in":3600}"#;

#[rstest::rstest]
#[case::alice(
    ALICE,
    r#"{"verdict":"ALLOW"}"#,
    r#"{"verdict":"BLOCK","message":"nope"}"#,
    "nope"
)]
#[case::onyx(
    ONYX,
    r#"{"allowed":true}"#,
    r#"{"allowed":false,"violated_rules":["pii"]}"#,
    "Violations: pii"
)]
#[case::openai_moderation(OPENAI, MODERATION_CLEAN, MODERATION_FLAGGED, "violence")]
#[case::noma_v2(
    NOMA,
    r#"{"action":"NONE"}"#,
    r#"{"action":"BLOCKED","violation_reason":"unsafe"}"#,
    "unsafe"
)]
#[case::ovalix(
    OVALIX,
    r#"{"action_type":"none"}"#,
    r#"{"action_type":"block","modified_data":{"content":"blocked by test"}}"#,
    "blocked by test"
)]
#[case::rubrik(
    RUBRIK,
    r#"{"choices":[]}"#,
    r#"{"choices":[{"message":{"content":"Prompt blocked by policy."}}]}"#,
    "Prompt blocked by policy."
)]
#[tokio::test]
async fn scan_apply_only_vendors_allow_and_block_as_their_class_does(
    #[case] params: &str,
    #[case] allow: &str,
    #[case] block: &str,
    #[case] token: &str,
) {
    let (allowed, allow_requests) = apply_default(params, 200, allow).await;
    let (blocked, block_requests) = apply_default(params, 200, block).await;

    assert_eq!(allowed.unwrap().texts, Some(vec!["scan me".to_owned()]));
    assert_eq!(allow_requests, 1);
    let failure = blocked.unwrap_err();
    assert!(format!("{failure:?}").contains(token), "{failure:?}");
    assert_eq!(block_requests, 1);
}

#[tokio::test]
async fn scan_ovalix_checkpoint_failures_raise_a_guardrail_failure() {
    let (outcome, requests) = apply_default(OVALIX, 500, "{}").await;

    let failure = outcome.unwrap_err();
    assert!(
        format!("{failure:?}").contains("GuardrailRaised"),
        "{failure:?}"
    );
    assert_eq!(requests, 1);
}

#[rstest::rstest]
#[case::explicit_key_first(
    Some("param-key"),
    Some("env-key"),
    Some("global-key"),
    Some("openai-key"),
    "Bearer param-key"
)]
#[case::environment_next(
    None,
    Some("env-key"),
    Some("global-key"),
    Some("openai-key"),
    "Bearer env-key"
)]
#[case::global_api_key_next(
    None,
    None,
    Some("global-key"),
    Some("openai-key"),
    "Bearer global-key"
)]
#[case::openai_key_last(None, None, None, Some("openai-key"), "Bearer openai-key")]
#[tokio::test]
async fn scan_openai_moderation_picks_the_explicit_key_then_the_environment_then_the_global_keys(
    #[case] explicit: Option<&str>,
    #[case] environment: Option<&str>,
    #[case] global: Option<&str>,
    #[case] openai: Option<&str>,
    #[case] expected: &str,
) {
    let key = explicit.map_or_else(String::new, |value| format!(r#""api_key":"{value}","#));
    let params = format!(
        r#"{{"guardrail":"openai_moderation","mode":"pre_call",{key}"model":"text-moderation-latest","streaming_sampling_rate":3,"api_base":"BASE/v1"}}"#
    );
    let mut settings = ports();
    settings.environment = Arc::new(
        environment
            .map(|value| ("OPENAI_API_KEY".to_owned(), value.to_owned()))
            .into_iter()
            .collect::<BTreeMap<String, String>>(),
    );
    settings.global_keys = GlobalApiKeys {
        api_key: global.map(SecretString::from),
        openai_key: openai.map(SecretString::from),
    };
    let fixture = serve(200, MODERATION_CLEAN).await;

    apply_once(settings, &params, &fixture).await.unwrap();

    let seen = fixture.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authorization.as_deref(), Some(expected));
    assert!(
        seen[0].body.contains(r#""model":"text-moderation-latest""#),
        "{}",
        seen[0].body
    );
}

#[tokio::test]
async fn scan_policy_builder_vendors_follow_the_policy_proxy_routes() {
    let proxy = serve(200, r#"{"allowed":true}"#).await;
    let environment = BTreeMap::from([("HTTP_PROXY".to_owned(), proxy.base.clone())]);
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap());
    let mut settings = ports();
    settings.client = ProxiedClient::outbound(&policy).unwrap();
    let params = r#"{"guardrail":"onyx","mode":"pre_call","api_key":"onyx-key","api_base":"http://127.0.0.1:1"}"#;

    apply_once(settings, params, &proxy).await.unwrap();

    let seen = proxy.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authority.as_deref(), Some("127.0.0.1:1"));
}

struct ScriptedPoster {
    replies: Mutex<VecDeque<PostReply>>,
}

#[async_trait]
impl Agent365Poster for ScriptedPoster {
    async fn post(
        &self,
        _url: &str,
        _headers: &HeaderMap,
        _body: &[u8],
        _timeout: Duration,
    ) -> Result<PostReply, Agent365PosterError> {
        Ok(self.replies.lock().unwrap().pop_front().unwrap())
    }
}

fn agent_365_hook(verdict: &str) -> Agent365Hook {
    let replies = [TOKEN_REPLY, verdict]
        .into_iter()
        .map(|body| PostReply {
            status: StatusCode::OK,
            body: body.as_bytes().to_vec(),
        })
        .collect();
    let poster = Arc::new(ScriptedPoster {
        replies: Mutex::new(replies),
    });
    let settings = Agent365Settings {
        guardrail_name: "agent-365-guard".to_owned(),
        tenant_id: "tenant-abc".to_owned(),
        client_id: "client-xyz".to_owned(),
        client_secret: SecretString::from("secret-123"),
        request_timeout: None,
        unreachable_fallback: UnreachableFallback::FailClosed,
        event_hook: None,
        default_on: false,
    };
    let guard = Agent365Guardrail::new(settings, poster, true, Arc::new(SystemTime::now)).unwrap();
    Agent365Hook { guard }
}

#[tokio::test]
async fn scan_agent_365_pre_call_blocks_on_a_defender_verdict() {
    let hook = agent_365_hook(
        r#"{"allowed":false,"defender":{"status":"Evaluated","message":"Prompt injection detected"},"correlationId":"corr-2"}"#,
    );
    let mut data: Object = serde_json::from_str(MCP_CALL).unwrap();

    let failure = hook
        .pre_call(&caller(), &mut data, "call_mcp_tool")
        .await
        .unwrap_err();

    let text = format!("{failure:?}");
    assert!(text.contains("Blocked by Microsoft Defender"), "{text}");
    assert!(text.contains("Prompt injection detected"), "{text}");
}

#[tokio::test]
async fn scan_agent_365_pre_call_lets_an_allowed_verdict_through() {
    let hook = agent_365_hook(r#"{"allowed":true,"defender":{"status":"Evaluated"}}"#);
    let mut data: Object = serde_json::from_str(MCP_CALL).unwrap();

    let outcome = hook
        .pre_call(&caller(), &mut data, "call_mcp_tool")
        .await
        .unwrap();

    assert!(matches!(outcome, PreCallOutcome::Data(_)), "{outcome:?}");
}

#[rstest::rstest]
#[case::list_without_headers("list_mcp_tools", r#"{"mcp_tool_name":"search"}"#, false)]
#[case::list_with_headers("list_mcp_tools", r#"{"extra_headers":{"x-trace":"trace-id"}}"#, true)]
#[case::call_with_tool(
    "call_mcp_tool",
    r#"{"mcp_tool_name":"search","extra_headers":{"x-trace":"trace-id"}}"#,
    true
)]
#[case::other_call_type("completion", r#"{"extra_headers":{"x-trace":"trace-id"}}"#, false)]
#[tokio::test]
async fn scan_mcp_jwt_signer_signs_only_the_calls_it_owns(
    #[case] call_type: &str,
    #[case] data_json: &str,
    #[case] signs: bool,
) {
    let (held, store) = runtime(ports());
    let params = r#"{"guardrail":"mcp_jwt_signer","mode":"pre_mcp_call","api_key":"test-key","api_base":"https://mcp.example","guard_name":"signer","auth_token":"token"}"#;
    install(&held, "signer-calls", params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("signer-calls").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("MCP JWT signer did not build as a vendor hook");
    };
    let mut data: Object = serde_json::from_str(data_json).unwrap();

    let outcome = hook
        .pre_call(&caller(), &mut data, call_type)
        .await
        .unwrap();

    assert_eq!(
        matches!(outcome, PreCallOutcome::Data(_)),
        signs,
        "{outcome:?}"
    );
}
