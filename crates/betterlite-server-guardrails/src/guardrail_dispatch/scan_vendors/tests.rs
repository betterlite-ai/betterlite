#![cfg(test)]

use std::future::IntoFuture as _;
use std::io;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::hook_registry::wire;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::tests::{caller, install, ports, runtime};

const fn hook_expectations(
    apply: bool,
    pre_call: bool,
    post_call: bool,
    streaming_chunk: bool,
) -> (bool, bool, bool, bool) {
    (apply, pre_call, post_call, streaming_chunk)
}

#[rstest::rstest]
#[case::alice(
    wire::ALICE,
    "AliceGuardrail",
    "pre_call",
    hook_expectations(true, false, false, false)
)]
#[case::onyx(
    wire::ONYX,
    "OnyxGuardrail",
    "pre_call",
    hook_expectations(true, false, false, false)
)]
#[case::openai_moderation(
    wire::OPENAI_MODERATION,
    "OpenAIModerationGuardrail",
    "pre_call",
    hook_expectations(true, false, false, false)
)]
#[case::noma_v2(
    wire::NOMA_V2,
    "NomaV2Guardrail",
    "pre_call",
    hook_expectations(true, false, false, false)
)]
#[case::ovalix(
    wire::OVALIX,
    "OvalixGuardrail",
    "pre_call",
    hook_expectations(true, false, false, false)
)]
#[case::mcp_jwt_signer(
    wire::MCP_JWT_SIGNER,
    "MCPJWTSigner",
    "pre_mcp_call",
    hook_expectations(false, true, false, false)
)]
#[case::rubrik(
    wire::RUBRIK,
    "RubrikLogger",
    "pre_call",
    hook_expectations(true, false, false, false)
)]
#[case::azure_prompt_shield(
    wire::AZURE_PROMPT_SHIELD,
    "AzureContentSafetyPromptShieldGuardrail",
    "pre_call",
    hook_expectations(true, true, false, false)
)]
#[case::azure_text_moderations(
    wire::AZURE_TEXT_MODERATIONS,
    "AzureContentSafetyTextModerationGuardrail",
    "pre_call",
    hook_expectations(true, true, true, true)
)]
#[case::agent_365(
    wire::AGENT_365,
    "Agent365Guardrail",
    "pre_mcp_call",
    hook_expectations(false, true, false, false)
)]
#[tokio::test]
async fn scan_held_vendor_kinds_build_with_litellm_classes_and_overrides(
    #[case] kind: &str,
    #[case] class_name: &str,
    #[case] mode: &str,
    #[case] expected: (bool, bool, bool, bool),
) {
    let params = format!(
        r#"{{"guardrail":"{kind}","mode":"{mode}","api_key":"test-key","api_base":"http://127.0.0.1:1","guard_name":"scan-test","tenant_id":"tenant","client_id":"client","client_secret":"secret","auth_token":"token","tracker_api_base":"http://127.0.0.1:1","tracker_api_key":"test-key","application_id":"test-app","default_on":true}}"#
    );
    let id = format!("scan-{}", kind.replace('/', "-"));
    let (held, store) = runtime(ports());
    install(&held, &id, &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live(&id).await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("{kind} did not build as a vendor hook");
    };
    let overrides = hook.overrides();
    assert_eq!(hook.class_name(), class_name, "{kind}");
    assert_eq!(
        (
            overrides.apply_guardrail,
            overrides.request.pre_call,
            overrides.post_call.success,
            overrides.streaming.chunk,
        ),
        expected,
        "{kind}"
    );
}

#[tokio::test]
async fn scan_openai_moderation_uses_global_api_key_when_params_and_environment_are_empty() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen_by_handler = Arc::clone(&seen);
    let answer = move |_uri: Uri, headers: HeaderMap, _body: Bytes| {
        let captured = Arc::clone(&seen_by_handler);
        async move {
            captured.lock().unwrap().push(
                headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
            );
            (
                axum::http::StatusCode::OK,
                [("content-type", "application/json")],
                r#"{"id":"scan","model":"omni-moderation-latest","results":[{"flagged":false,"categories":{},"category_scores":{}}]}"#,
            )
        }
    };
    let mut server = JoinSet::<io::Result<()>>::new();
    server.spawn(axum::serve(listener, Router::new().fallback(answer)).into_future());

    let mut settings = ports();
    settings.global_keys = GlobalApiKeys {
        api_key: Some(SecretString::from("global-key")),
        openai_key: Some(SecretString::from("openai-key")),
    };
    let (held, store) = runtime(settings);
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call","api_base":"http://{address}/v1"}}"#,
        wire::OPENAI_MODERATION
    );
    install(&held, "global-key", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("global-key").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("OpenAI moderation did not build as a vendor hook");
    };
    let mut data: Object = serde_json::from_str("{}").unwrap();
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{"texts":["scan me"]}"#).unwrap();
    hook.apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        [Some("Bearer global-key".to_owned())]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn scan_mcp_jwt_signer_writes_its_bearer_header_back_to_hook_data() {
    let (held, store) = runtime(ports());
    let params = r#"{"guardrail":"mcp_jwt_signer","mode":"pre_mcp_call","api_key":"test-key","api_base":"https://mcp.example","guard_name":"signer","auth_token":"token"}"#;
    install(&held, "signer", params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("signer").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("MCP JWT signer did not build as a vendor hook");
    };
    let mut data: Object = serde_json::from_str(
        r#"{"mcp_tool_name":"search","extra_headers":{"x-trace":"trace-id"}}"#,
    )
    .unwrap();
    hook.pre_call(&caller(), &mut data, "call_mcp_tool")
        .await
        .unwrap();

    let GuardrailValue::Object(headers) = data.get("extra_headers").unwrap() else {
        panic!("signer did not keep its extra headers");
    };
    let Some(GuardrailValue::Text(authorization)) = headers.get("Authorization") else {
        panic!("signer did not write an Authorization header");
    };
    assert!(authorization.starts_with("Bearer "));
    assert_eq!(
        headers.get("x-trace"),
        Some(&GuardrailValue::Text("trace-id".to_owned()))
    );
}

#[tokio::test]
async fn scan_azure_text_moderation_returns_a_block_frame_for_a_flagged_chunk() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let answer = |_uri: Uri, _headers: HeaderMap, _body: Bytes| async {
        (
            axum::http::StatusCode::OK,
            [("content-type", "application/json")],
            r#"{"categoriesAnalysis":[{"category":"Hate","severity":2}]}"#,
        )
    };
    let mut server = JoinSet::<io::Result<()>>::new();
    server.spawn(axum::serve(listener, Router::new().fallback(answer)).into_future());

    let (held, store) = runtime(ports());
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call","api_key":"azure-key","api_base":"http://{address}"}}"#,
        wire::AZURE_TEXT_MODERATIONS
    );
    install(&held, "azure-stream", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("azure-stream").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("Azure text moderation did not build as a vendor hook");
    };
    let returned = hook.streaming_chunk(&caller(), "flagged").await.unwrap();

    assert!(returned.unwrap().starts_with("data: "));
    server.shutdown().await;
}

#[test]
fn scan_port_helpers_distinguish_absent_null_and_invalid_values() {
    use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;

    assert_eq!(super::timeout_param(None, "timeout").unwrap(), None);
    assert_eq!(
        super::timeout_param(Some(&GuardrailValue::Null), "timeout").unwrap(),
        None
    );
    assert!(
        super::timeout_param(Some(&GuardrailValue::Text("bad".to_owned())), "timeout").is_err()
    );

    let mut extra = OpaqueParams::default();
    assert_eq!(super::extra_text(&extra, "api_key").unwrap(), None);
    extra.0.insert("api_key".to_owned(), GuardrailValue::Null);
    assert_eq!(super::extra_text(&extra, "api_key").unwrap(), None);
    extra.0.insert(
        "api_key".to_owned(),
        GuardrailValue::Text("secret".to_owned()),
    );
    assert_eq!(
        super::extra_text(&extra, "api_key").unwrap().as_deref(),
        Some("secret")
    );
    extra
        .0
        .insert("api_key".to_owned(), GuardrailValue::Boolean(true));
    assert!(super::extra_text(&extra, "api_key").is_err());
}
