#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::apply_vendors::APPLY_ONLY;
use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::scan_vendors::PRE_CALL_ONLY;
use super::super::tests::test_ports::{RecordingMcp, mcp_ports, ports};
use super::super::tests::{caller, install, runtime};

const END_USER: &str = r#"{"guardrail":"mcp_end_user_permission","mode":"pre_call"}"#;
const TOOLS: &str = r#"{"tools":[
    {"type":"function","function":{"name":"git-read"}},
    {"type":"function","name":"wiki-read"},
    {"type":"function","name":"repo-write"},
    {"type":"function","name":"local"}
]}"#;
const SERVERS: &str = r#"{"tools":[
    {"type":"mcp","server_url":"litellm_proxy/mcp/zeta"},
    {"type":"mcp","server_url":"litellm_proxy/mcp/known"},
    {"type":"mcp","server_url":"litellm_proxy/mcp/alpha"}
]}"#;

async fn held_mcp(params: &str, fake: &Arc<RecordingMcp>) -> Arc<LiveGuardrail> {
    let mut settings = ports();
    settings.mcp = mcp_ports(fake);
    let (held, store) = runtime(settings);
    install(&held, "mcp", params).await;
    GuardrailClasses::new(held, store)
        .live("mcp")
        .await
        .unwrap()
}

fn end_user(permission: &str) -> RecordingMcp {
    let raw = format!(r#"{{"user_id":"sam","blocked":false,"object_permission":{permission}}}"#);
    RecordingMcp::new(
        Some(serde_json::from_str(&raw).unwrap()),
        vec!["wiki".to_owned()],
        BTreeSet::new(),
    )
}

async fn filtered(live: &LiveGuardrail) -> GuardrailApiInputs {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("MCP end-user permission did not build as a vendor hook");
    };
    assert_eq!(hook.class_name(), "MCPEndUserPermissionGuardrail");
    assert_eq!(hook.overrides(), APPLY_ONLY);
    let mut request: Object =
        serde_json::from_str(r#"{"user_api_key_end_user_id":"sam"}"#).unwrap();
    hook.apply_guardrail(
        serde_json::from_str(TOOLS).unwrap(),
        &mut request,
        GuardrailInputType::Request,
        None,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn mcp_kind_end_user_permission_keeps_only_the_end_users_servers() {
    let fake = Arc::new(end_user(
        r#"{"object_permission_id":"perm","mcp_servers":["git"],"mcp_access_groups":["engineering"]}"#,
    ));
    let live = held_mcp(END_USER, &fake).await;
    let expected = serde_json::from_str::<GuardrailApiInputs>(
        r#"{"tools":[
            {"type":"function","function":{"name":"git-read"}},
            {"type":"function","name":"wiki-read"},
            {"type":"function","name":"local"}
        ]}"#,
    )
    .unwrap();
    assert_eq!(filtered(&live).await, expected);
    assert_eq!(fake.users.lock().unwrap().as_slice(), ["sam"]);
    assert_eq!(
        fake.groups.lock().unwrap().as_slice(),
        [vec!["engineering".to_owned()]]
    );
}

#[rstest]
#[case::no_row(RecordingMcp::default())]
#[case::no_limits(end_user(r#"{"object_permission_id":"perm"}"#))]
#[tokio::test]
async fn mcp_kind_end_user_permission_keeps_every_tool_without_limits(
    #[case] answer: RecordingMcp,
) {
    let fake = Arc::new(answer);
    let live = held_mcp(END_USER, &fake).await;
    let unchanged = serde_json::from_str::<GuardrailApiInputs>(TOOLS).unwrap();
    assert_eq!(filtered(&live).await, unchanged);
    assert_eq!(fake.users.lock().unwrap().as_slice(), ["sam"]);
    assert!(fake.groups.lock().unwrap().is_empty());
}

fn registered_known() -> Arc<RecordingMcp> {
    let registered = BTreeSet::from(["known".to_owned()]);
    Arc::new(RecordingMcp::new(None, Vec::new(), registered))
}

async fn security_pre_call(
    live: &LiveGuardrail,
    data: &mut Object,
) -> Result<PreCallOutcome, GuardrailFailure> {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("MCP security did not build as a vendor hook");
    };
    assert_eq!(hook.class_name(), "MCPSecurityGuardrail");
    assert_eq!(hook.overrides(), PRE_CALL_ONLY);
    hook.pre_call(&caller(), data, "acompletion").await
}

#[tokio::test]
async fn mcp_kind_security_blocks_unregistered_servers_with_a_400() {
    let fake = registered_known();
    let live = held_mcp(
        r#"{"guardrail":"mcp_security","mode":"pre_call","default_on":true,"on_violation":"block"}"#,
        &fake,
    )
    .await;
    let mut data: Object = serde_json::from_str(SERVERS).unwrap();
    let failure = security_pre_call(&live, &mut data).await.unwrap_err();
    let names = ["alpha", "zeta"].map(|name| GuardrailValue::Text(name.to_owned()));
    let expected = GuardrailFailure::HttpObject {
        status: 400,
        detail: IndexMap::from([
            ("error".to_owned(), GuardrailValue::Text("Violated guardrail policy".to_owned())),
            ("guardrail".to_owned(), GuardrailValue::Text("mcp_security".to_owned())),
            ("unregistered_servers".to_owned(), GuardrailValue::Array(names.to_vec())),
            (
                "detection_message".to_owned(),
                GuardrailValue::Text("MCP Security: request references unregistered MCP server(s): alpha, zeta. Only servers registered on this gateway are allowed.".to_owned()),
            ),
        ]),
    };
    assert_eq!(failure, expected);
    assert_eq!(fake.registry_reads.load(Ordering::Relaxed), 1);
}

#[rstest]
#[case::alert(
    r#"{"guardrail":"mcp_security","mode":"pre_call","default_on":true}"#,
    1
)]
#[case::default_off(
    r#"{"guardrail":"mcp_security","mode":"pre_call","on_violation":"block"}"#,
    0
)]
#[tokio::test]
async fn mcp_kind_security_hands_the_request_back(#[case] params: &str, #[case] reads: usize) {
    let fake = registered_known();
    let live = held_mcp(params, &fake).await;
    let mut data: Object = serde_json::from_str(SERVERS).unwrap();
    let outcome = security_pre_call(&live, &mut data).await.unwrap();
    assert_eq!(
        outcome,
        PreCallOutcome::Data(serde_json::from_str(SERVERS).unwrap())
    );
    assert_eq!(fake.registry_reads.load(Ordering::Relaxed), reads);
}
