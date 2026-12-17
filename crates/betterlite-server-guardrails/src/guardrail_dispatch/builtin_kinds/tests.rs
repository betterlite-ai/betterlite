use super::super::tests::{install, ports, runtime};
use super::super::vendor_hook::VendorHook as _;
use super::super::{classes::GuardrailClasses, live::LiveGuardrail};
use super::scan_cache::{SCAN_CACHE_TTL_SECONDS, UsageScanCache};
use axum::Router;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_scan_cache::ScanCacheStore as _;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

async fn live(id: &str, params: &str) -> Arc<LiveGuardrail> {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    GuardrailClasses::new(held, store).live(id).await.unwrap()
}

fn assert_vendor(
    live: &LiveGuardrail,
    class_name: &str,
    pre: bool,
    moderation: bool,
    post: bool,
    stream: bool,
    apply: bool,
) {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    assert_eq!(hook.class_name(), class_name);
    let overrides = live.overrides();
    assert_eq!(overrides.request.pre_call, pre);
    assert_eq!(overrides.request.moderation, moderation);
    assert_eq!(overrides.post_call.success, post);
    assert_eq!(overrides.streaming.iterator, stream);
    assert_eq!(overrides.apply_guardrail, apply);
}

#[tokio::test]
async fn builtin_bedrock_builds_with_its_five_hooks() {
    let guardrail = live(
        "bedrock",
        r#"{"guardrail":"bedrock","mode":"pre_call","guardrailIdentifier":"identifier","guardrailVersion":"1"}"#,
    )
    .await;
    assert_vendor(&guardrail, "BedrockGuardrail", true, true, true, true, true);
}

#[tokio::test]
async fn builtin_bedrock_blocks_a_flagged_prompt_through_its_production_runtime() {
    let server = bedrock_server().await;
    let guardrail = live(
        "bedrock-http",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"pre_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    let failure = guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect_err("Bedrock blocks a flagged prompt");
    assert!(matches!(failure, GuardrailFailure::ModifyResponse(_)));
}

#[tokio::test]
async fn builtin_bedrock_blocks_a_flagged_prompt_in_moderation() {
    let server = bedrock_server().await;
    let guardrail = live(
        "bedrock-moderation",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"during_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let mut data = lakera_data();
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("Bedrock moderation blocks a flagged prompt");
    assert!(matches!(failure, GuardrailFailure::ModifyResponse(_)));
}

#[tokio::test]
async fn builtin_bedrock_masks_a_flagged_prompt_through_its_production_runtime() {
    let server = bedrock_server_with_response(
        r#"{"action":"NONE","outputs":[{"text":"sanitized prompt"}],"usage":{"textUnits":1}}"#,
    )
    .await;
    let guardrail = live(
        "bedrock-mask",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"pre_call","default_on":true,"mask_request_content":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect("the passing scan returns the masked request");
    let GuardrailValue::Array(messages) = data.get("messages").unwrap() else {
        panic!("the request messages remain an array");
    };
    let GuardrailValue::Object(message) = messages.first().unwrap() else {
        panic!("the request message remains an object");
    };
    assert_eq!(
        message.get("content"),
        Some(&GuardrailValue::Text("sanitized prompt".to_owned()))
    );
}

#[tokio::test]
async fn builtin_bedrock_masks_a_response_through_its_production_runtime() {
    let server = bedrock_server_with_response(
        r#"{"action":"NONE","outputs":[{"text":"sanitized response"}],"usage":{"textUnits":1}}"#,
    )
    .await;
    let guardrail = live(
        "bedrock-response-mask",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"post_call","default_on":true,"mask_response_content":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let mut data = lakera_data();
    let mut response: GuardrailValue = serde_json::from_str(
        r#"{"id":"response-id","model":"model","choices":[{"message":{"role":"assistant","content":"original response"}}]}"#,
    )
    .unwrap();
    let updated = guardrail
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .expect("the response scan succeeds");
    assert_eq!(updated.as_ref(), Some(&response));
    assert!(matches!(
        &response,
        GuardrailValue::Object(fields)
            if matches!(fields.get("choices"), Some(GuardrailValue::Array(choices))
                if matches!(choices.first(), Some(GuardrailValue::Object(choice))
                    if matches!(choice.get("message"), Some(GuardrailValue::Object(message))
                        if message.get("content") == Some(&GuardrailValue::Text("sanitized response".to_owned())))))
    ));
}

#[tokio::test]
async fn builtin_bedrock_scan_cache_round_trips_hashes_with_litellm_ttl() {
    let cache = UsageScanCache {
        cache: ports().usage_cache,
    };
    let hashes = vec!["first-hash".to_owned(), "second-hash".to_owned()];
    cache
        .set(
            "guardrail_scanned_texts:bedrock:session",
            hashes.clone(),
            SCAN_CACHE_TTL_SECONDS,
        )
        .await
        .unwrap();
    assert_eq!(
        cache
            .get("guardrail_scanned_texts:bedrock:session")
            .await
            .unwrap(),
        Some(hashes)
    );
    assert_eq!(SCAN_CACHE_TTL_SECONDS, 86_400_i64);
}

#[tokio::test]
async fn builtin_lakera_builds_with_its_two_hooks() {
    let guardrail = live("lakera", r#"{"guardrail":"lakera","mode":"pre_call"}"#).await;
    assert_vendor(
        &guardrail,
        "lakeraAI_Moderation",
        true,
        true,
        false,
        false,
        false,
    );
}

#[tokio::test]
async fn builtin_lakera_v2_builds_with_its_three_hooks() {
    let guardrail = live(
        "lakera-v2",
        r#"{"guardrail":"lakera_v2","mode":"pre_call","api_key":"test-key"}"#,
    )
    .await;
    assert_vendor(
        &guardrail,
        "LakeraAIGuardrail",
        true,
        true,
        true,
        false,
        false,
    );
}

struct LakeraServer {
    base: String,
    task: JoinHandle<()>,
}

impl Drop for LakeraServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn lakera_server(response: &'static str) -> LakeraServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(move || async move { (StatusCode::OK, response) });
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    LakeraServer {
        base: format!("http://{address}"),
        task,
    }
}

async fn bedrock_server() -> LakeraServer {
    bedrock_server_with_response(
        r#"{"action":"GUARDRAIL_INTERVENED","outputs":[{"text":"blocked text"}],"assessments":[{"topicPolicy":{"topics":[{"name":"denied","type":"DENY","action":"BLOCKED"}]}}],"usage":{"textUnits":7}}"#,
    )
    .await
}

async fn bedrock_server_with_response(response: &'static str) -> LakeraServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().fallback(move || async move { (StatusCode::OK, response) });
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    LakeraServer {
        base: format!("http://{address}"),
        task,
    }
}

fn lakera_data() -> Object {
    let mut message = BTreeMap::new();
    message.insert("role".to_owned(), GuardrailValue::Text("user".to_owned()));
    message.insert(
        "content".to_owned(),
        GuardrailValue::Text("malicious prompt".to_owned()),
    );
    BTreeMap::from([(
        "messages".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(message)]),
    )])
}

#[tokio::test]
async fn builtin_lakera_blocks_only_the_moderation_hook_selected_by_its_default() {
    let server = lakera_server(r#"{"results":[{"flagged":true}]}"#).await;
    let guardrail = live(
        "lakera-http",
        &format!(
            r#"{{"guardrail":"lakera","mode":["pre_call","during_call"],"api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    assert!(matches!(
        guardrail.pre_call(&caller, &mut data, "completion").await,
        Ok(PreCallOutcome::Unchanged)
    ));
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("the selected moderation hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_blocks_a_flagged_prompt_in_pre_call() {
    let server = lakera_server(
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"prompt_attack/jailbreak"}],"payload":[]}"#,
    )
    .await;
    let guardrail = live(
        "lakera-v2-http",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"pre_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    let failure = guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect_err("the v2 pre-call hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_passes_a_clean_prompt() {
    let server = lakera_server(r#"{"flagged":false,"breakdown":[],"payload":[]}"#).await;
    let guardrail = live(
        "lakera-v2-clean",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"pre_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect("a clean Lakera v2 answer passes");
}

#[tokio::test]
async fn builtin_lakera_v2_masks_pii_from_a_flagged_prompt() {
    let server = lakera_server(
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"pii/email"}],"payload":[{"message_id":0,"start":6,"end":19,"detector_type":"pii/email"}]}"#,
    )
    .await;
    let guardrail = live(
        "lakera-v2-mask",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"pre_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut message = BTreeMap::new();
    message.insert("role".to_owned(), GuardrailValue::Text("user".to_owned()));
    message.insert(
        "content".to_owned(),
        GuardrailValue::Text("email a@example.com".to_owned()),
    );
    let mut data = BTreeMap::from([(
        "messages".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(message)]),
    )]);
    guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect("PII-only responses are masked");
    let GuardrailValue::Array(messages) = data.get("messages").unwrap() else {
        panic!("the request messages remain an array");
    };
    let GuardrailValue::Object(message) = messages.first().unwrap() else {
        panic!("the request message remains an object");
    };
    assert_eq!(
        message.get("content"),
        Some(&GuardrailValue::Text("email [MASKED EMAIL]".to_owned()))
    );
}
