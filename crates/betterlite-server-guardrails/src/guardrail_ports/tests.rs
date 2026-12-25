#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::{ToolInputPolicy, ToolOutputPolicy};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::callback::CallbackSpec;
use betterlite_guardrails::tool_policy::{
    RequestToolNames as _, ToolPolicyGuardrail, ToolPolicyLookup as _,
};
use rstest::rstest;

use super::tool_policy::{AuthToolNames, StoreToolPolicies};

#[test]
fn tool_policy_tracks_refresh() {
    let registry = Arc::new(Mutex::new(ToolPolicyRegistry::default()));
    let policies = StoreToolPolicies {
        registry: Arc::clone(&registry),
    };
    assert!(!policies.is_initialized());
    assert_eq!(policies.output_policy("search"), "untrusted");
    {
        let mut state = registry.lock().unwrap();
        state.initialized = true;
        state
            .output_policies
            .insert("search".to_owned(), ToolOutputPolicy::Trusted);
        state
            .input_policies
            .insert("write".to_owned(), ToolInputPolicy::Trusted)
    };
    assert!(policies.is_initialized());
    assert_eq!(policies.output_policy("search"), "trusted");
    assert_eq!(policies.output_policy("write"), "untrusted");
    assert_eq!(
        policies.effective_policies(&["write".to_owned(), "search".to_owned()], None, None),
        BTreeMap::from([
            ("write".to_owned(), "trusted".to_owned()),
            ("search".to_owned(), "untrusted".to_owned()),
        ])
    );
}

#[test]
fn tool_policy_permission_blocks() {
    let mut registry = ToolPolicyRegistry::default();
    registry
        .input_policies
        .insert("send".to_owned(), ToolInputPolicy::Trusted);
    registry
        .input_policies
        .insert("delete".to_owned(), ToolInputPolicy::Blocked);
    registry
        .blocked_tools_by_permission
        .insert("key".to_owned(), vec!["send".to_owned()]);
    registry
        .blocked_tools_by_permission
        .insert("team".to_owned(), vec!["fetch".to_owned()]);
    let policies = StoreToolPolicies {
        registry: Arc::new(Mutex::new(registry)),
    };
    let tools = ["send", "fetch", "delete"].map(str::to_owned);
    assert_eq!(
        policies.effective_policies(&tools, Some(" key "), Some("team")),
        BTreeMap::from([
            ("send".to_owned(), "blocked".to_owned()),
            ("fetch".to_owned(), "blocked".to_owned()),
            ("delete".to_owned(), "blocked".to_owned()),
        ])
    );
    assert_eq!(
        policies.effective_policies(&tools, None, None),
        BTreeMap::from([
            ("send".to_owned(), "trusted".to_owned()),
            ("fetch".to_owned(), "untrusted".to_owned()),
            ("delete".to_owned(), "blocked".to_owned()),
        ])
    );
}

#[rstest]
#[case::chat("/v1/chat/completions", &["nested", "legacy", "legacy"])]
#[case::deployment("/openai/deployments/test/chat/completions", &["nested", "legacy", "legacy"])]
#[case::responses("/v1/responses", &["top", "server"])]
#[case::anthropic("/v1/messages", &["top", "nested"])]
#[case::gemini("/v1beta/models/gemini:generateContent", &["declared"])]
#[case::mcp("/mcp/call_tool", &["direct"])]
#[case::other("/v1/embeddings", &[])]
#[case::unknown("/unknown", &[])]
fn tool_policy_route_names(#[case] route: &str, #[case] expected: &[&str]) {
    let data: BTreeMap<String, GuardrailValue> = serde_json::from_str(
        r#"{
        "tools":[
            {"type":"function","name":"top","function":{"name":"nested"}},
            {"type":"mcp","server_label":"server"},
            {"functionDeclarations":[{"name":"declared"}]}
        ],
        "functions":[{"name":"legacy"},{"name":"legacy"}],
        "name":"direct"
    }"#,
    )
    .unwrap();
    let names = AuthToolNames::new().unwrap();
    assert_eq!(names.names(route, &data), expected);
}

#[test]
fn tool_policy_bad_tool_list() {
    let names = AuthToolNames::new().unwrap();
    let data = BTreeMap::from([("tools".to_owned(), GuardrailValue::Boolean(true))]);
    assert!(names.names("/v1/chat/completions", &data).is_empty());
}

#[test]
fn tool_policy_oversized_route() {
    let names = AuthToolNames::new().unwrap();
    let data = BTreeMap::from([("name".to_owned(), GuardrailValue::Text("tool".to_owned()))]);
    assert!(names.names(&"x".repeat(4097), &data).is_empty());
}

async fn factory_policy(registry: Arc<Mutex<ToolPolicyRegistry>>) -> ToolPolicyGuardrail {
    let factories = GuardrailFactories::new(
        Arc::new(StoreToolPolicies { registry }),
        Arc::new(AuthToolNames::new().unwrap()),
    );
    let params =
        decode_litellm_params(br#"{"guardrail":"tool_policy","mode":"pre_call"}"#).unwrap();
    let mut callbacks = factories
        .build("tool_policy", &params, "policy", true)
        .await
        .unwrap();
    let CallbackSpec::ToolPolicy(policy) = callbacks.pop().unwrap().spec else {
        panic!("expected the tool policy callback");
    };
    policy
}

#[tokio::test]
async fn tool_policy_factory_observes_team_refresh() {
    let registry = Arc::new(Mutex::new(ToolPolicyRegistry::default()));
    let policy = factory_policy(Arc::clone(&registry)).await;
    let mut data = serde_json::from_str(
        r#"{
        "user_api_key_request_route":"/v1/responses",
        "tools":[{"type":"custom","name":"publish"}],
        "metadata":{"user_api_key_team_object_permission_id":"writers"}
    }"#,
    )
    .unwrap();
    let request = GuardrailInputType::Request;
    let inputs = GuardrailApiInputs::default();
    policy
        .apply_guardrail(inputs.clone(), &mut data, request, None)
        .await
        .unwrap();
    {
        let mut state = registry.lock().unwrap();
        state.initialized = true;
        state
            .blocked_tools_by_permission
            .insert("writers".to_owned(), vec!["publish".to_owned()])
    };
    let failure = policy
        .apply_guardrail(inputs, &mut data, request, None)
        .await
        .unwrap_err();
    let GuardrailFailure::HttpObject { status, detail } = failure else {
        panic!("expected the tool policy refusal");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("blocked_tools"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "publish".to_owned()
        )]))
    );
}

#[tokio::test]
async fn tool_policy_factory_rejects_unknown_output() {
    let mut registry = ToolPolicyRegistry::default();
    registry
        .input_policies
        .insert("send".to_owned(), ToolInputPolicy::Trusted);
    registry.initialized = true;
    let policy = factory_policy(Arc::new(Mutex::new(registry))).await;
    let inputs = serde_json::from_str(r#"{"tool_calls":[{"function":{"name":"send"}}]}"#).unwrap();
    let mut data = serde_json::from_str(
        r#"{
        "messages":[
            {"role":"assistant","tool_calls":[{"id":"one","function":{"name":"unknown"}}]},
            {"role":"tool","tool_call_id":"one","content":"unverified"}
        ]
    }"#,
    )
    .unwrap();
    let failure = policy
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Response, None)
        .await
        .unwrap_err();
    let GuardrailFailure::HttpObject { status, detail } = failure else {
        panic!("expected a trust chain refusal");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("untrusted_sources"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "unknown".to_owned()
        )]))
    );
}
