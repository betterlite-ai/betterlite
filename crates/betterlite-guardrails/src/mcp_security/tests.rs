#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use rstest::rstest;
use tempfile::NamedTempFile;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

use super::McpSecurity;
use super::init::{Violation, initialize_mcp_security};
use super::ports::RegisteredServers;
use crate::guardrail_base::GuardrailBase;
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::hook_registry::kind::HookKind;
use crate::hook_registry::spec::{HookSettings, HookSpec};

const PARAMS: &[u8] = br#"{"guardrail":"mcp_security","mode":"pre_call"}"#;
const TOOLS: &str = r#"{"tools":[
    {"type":"mcp","server_url":"litellm_proxy/mcp/zulu"},
    {"type":"mcp","server_url":"litellm_proxy/mcp/known"},
    {"type":"mcp","server_url":"litellm_proxy/mcp/alpha/child"},
    {"type":"mcp","server_url":"litellm_proxy/mcp/zulu"},
    {"type":"mcp","server_url":"litellm_proxy/mcp/Known"}
]}"#;

#[rstest]
#[case::absent("", Violation::Alert)]
#[case::alert(r#","on_violation":"alert""#, Violation::Alert)]
#[case::warn(r#","on_violation":"warn""#, Violation::Alert)]
#[case::end_session(r#","on_violation":"end_session""#, Violation::Alert)]
#[case::block(r#","on_violation":"block""#, Violation::Block)]
fn initializer_maps_only_block(#[case] field: &str, #[case] expected: Violation) {
    let body = format!(r#"{{"guardrail":"mcp_security","mode":"pre_call"{field}}}"#);
    let params = decode_litellm_params(body.as_bytes()).unwrap();
    assert_eq!(params.base.fields.default_on, Some(false));
    let args = initialize_mcp_security(&params, Some("gateway")).unwrap();
    assert_eq!(args.guardrail_name, "gateway");
    assert_eq!(args.event_hook, params.mode);
    assert_eq!(args.on_violation, expected);
    assert!(!args.default_on);
}

fn params_with_default(enabled: bool) -> LitellmParams {
    let body =
        format!(r#"{{"guardrail":"mcp_security","mode":"pre_call","default_on":{enabled}}}"#);
    decode_litellm_params(body.as_bytes()).unwrap()
}

#[rstest]
#[case::enabled(true)]
#[case::disabled(false)]
fn initializer_keeps_explicit_default(#[case] enabled: bool) {
    let params = params_with_default(enabled);
    let args = initialize_mcp_security(&params, Some(" ")).unwrap();
    assert_eq!(args.default_on, enabled);
}

#[rstest]
#[case::missing(None)]
#[case::empty(Some(""))]
fn invalid_name(#[case] name: Option<&str>) {
    let params = decode_litellm_params(PARAMS).unwrap();
    let error = initialize_mcp_security(&params, name).unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP Security: guardrail_name is required"
    );
}

#[derive(Default)]
struct Registry(AtomicUsize);

#[async_trait]
impl RegisteredServers for Registry {
    async fn server_ids(&self) -> BTreeSet<String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        BTreeSet::from(["known".to_owned()])
    }
}

fn fixture(action: Violation, enabled: bool) -> (McpSecurity, Arc<Registry>) {
    let params = params_with_default(enabled);
    let args = initialize_mcp_security(&params, Some("gateway")).unwrap();
    let spec = HookSpec {
        config: HookSettings::from_params(&params, "gateway"),
        kind: HookKind::McpSecurity(Box::new(args)),
    };
    let base = GuardrailBase::new(spec.settings(), true).unwrap();
    let registry = Arc::new(Registry::default());
    let guard = McpSecurity {
        base,
        on_violation: action,
        registry: Arc::<Registry>::clone(&registry),
    };
    (guard, registry)
}

#[tokio::test]
async fn blocks_sorted_unique_unregistered_names() {
    let (guard, registry) = fixture(Violation::Block, true);
    assert_eq!(
        guard.get_supported_event_hooks(),
        Some(vec![GuardrailEventHooks::PreCall])
    );
    let data = serde_json::from_str(TOOLS).unwrap();
    let error = guard
        .pre_call_hook(&data, &BTreeSet::new())
        .await
        .unwrap_err();
    let GuardrailFailure::HttpObject { status, detail } = error else {
        panic!("expected an HTTP object");
    };
    assert_eq!(status, 400);
    assert_eq!(detail.len(), 4);
    assert_eq!(
        detail["error"],
        GuardrailValue::Text("Violated guardrail policy".to_owned())
    );
    assert_eq!(
        detail["guardrail"],
        GuardrailValue::Text("mcp_security".to_owned())
    );
    assert_eq!(
        detail["unregistered_servers"],
        serde_json::from_str::<GuardrailValue>(r#"["Known","alpha/child","zulu"]"#).unwrap()
    );
    assert_eq!(detail["detection_message"], GuardrailValue::Text(
        "MCP Security: request references unregistered MCP server(s): Known, alpha/child, zulu. Only servers registered on this gateway are allowed.".to_owned()
    ));
    assert_eq!(registry.0.load(Ordering::Relaxed), 1);
}

#[rstest]
#[case::absent("{}")]
#[case::empty(r#"{"tools":[]}"#)]
#[case::non_list(r#"{"tools":{}}"#)]
#[case::other_types(
    r#"{"tools":[
    null, "other", {}, {"server_url":"litellm_proxy/mcp/a"},
    {"type":"function","server_url":"litellm_proxy/mcp/b"},
    {"type":"mcp"}, {"type":"mcp","server_url":1},
    {"type":"mcp","server_url":"litellm_proxy/mcp/"},
    {"type":"mcp","server_url":"litellm_proxy/mcp"},
    {"type":"mcp","server_url":"https://litellm_proxy/mcp/c"},
    {"type":"mcp","server_url":"litellm_proxy/other/d"}
]}"#
)]
#[tokio::test]
async fn skips_registry_without_references(#[case] body: &str) {
    let (guard, registry) = fixture(Violation::Block, true);
    guard
        .pre_call_hook(&serde_json::from_str(body).unwrap(), &BTreeSet::new())
        .await
        .unwrap();
    assert_eq!(registry.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn default_off_runs_only_if_requested_and_not_suppressed() {
    let (guard, registry) = fixture(Violation::Block, false);
    let mut data = serde_json::from_str::<BTreeMap<String, GuardrailValue>>(TOOLS).unwrap();
    guard.pre_call_hook(&data, &BTreeSet::new()).await.unwrap();
    data.insert(
        "guardrails".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Text("gateway".to_owned())]),
    );
    guard
        .pre_call_hook(&data, &BTreeSet::from(["gateway".to_owned()]))
        .await
        .unwrap();
    assert_eq!(registry.0.load(Ordering::Relaxed), 0);
    assert!(matches!(
        guard.pre_call_hook(&data, &BTreeSet::new()).await,
        Err(GuardrailFailure::HttpObject { status: 400, .. })
    ));
    assert_eq!(registry.0.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn alert_logs_only_unknown_servers() {
    let (guard, registry) = fixture(Violation::Alert, true);
    let file = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .with_ansi(false)
        .with_writer(file.reopen().unwrap())
        .finish();
    let _capture = set_default(subscriber);
    let known = serde_json::from_str(
        r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy/mcp/known"}]}"#,
    )
    .unwrap();
    guard.pre_call_hook(&known, &BTreeSet::new()).await.unwrap();
    assert!(fs::read_to_string(file.path()).unwrap().is_empty());
    guard
        .pre_call_hook(&serde_json::from_str(TOOLS).unwrap(), &BTreeSet::new())
        .await
        .unwrap();
    let logs = fs::read_to_string(file.path()).unwrap();
    assert_eq!(logs.matches("WARN").count(), 1);
    assert!(logs.contains("Known, alpha/child, zulu."));
    assert_eq!(registry.0.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn registered_tool_passes_block_mode() {
    let (guard, registry) = fixture(Violation::Block, true);
    let data = serde_json::from_str(
        r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy/mcp/known"}]}"#,
    )
    .unwrap();
    guard.pre_call_hook(&data, &BTreeSet::new()).await.unwrap();
    assert_eq!(registry.0.load(Ordering::Relaxed), 1);
}
