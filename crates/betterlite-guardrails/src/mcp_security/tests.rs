#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::OnViolation;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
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
#[case::absent(None, Violation::Alert)]
#[case::alert(Some(OnViolation::Alert), Violation::Alert)]
#[case::warn(Some(OnViolation::Warn), Violation::Alert)]
#[case::end_session(Some(OnViolation::EndSession), Violation::Alert)]
#[case::block(Some(OnViolation::Block), Violation::Block)]
fn initializer_maps_only_block(#[case] action: Option<OnViolation>, #[case] expected: Violation) {
    let mut params = decode_litellm_params(PARAMS).unwrap();
    params.base.fields.on_violation = action;
    params.base.fields.default_on = None;
    let args = initialize_mcp_security(&params, Some("gateway")).unwrap();
    assert_eq!(args.guardrail_name, "gateway");
    assert_eq!(args.event_hook, params.mode);
    assert_eq!(args.on_violation, expected);
    assert!(!args.default_on);
    params.base.fields.default_on = Some(true);
    assert!(
        initialize_mcp_security(&params, Some(" "))
            .unwrap()
            .default_on
    );
    params.base.fields.default_on = Some(false);
    assert!(
        !initialize_mcp_security(&params, Some("gateway"))
            .unwrap()
            .default_on
    );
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

impl RegisteredServers for Registry {
    fn server_ids(&self) -> BTreeSet<String> {
        self.0.fetch_add(1, Ordering::Relaxed);
        BTreeSet::from(["known".to_owned()])
    }
}

fn fixture(action: Violation, enabled: bool) -> (McpSecurity, Arc<Registry>) {
    let mut params = decode_litellm_params(PARAMS).unwrap();
    params.base.fields.default_on = Some(enabled);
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

#[test]
fn blocks_sorted_unique_unregistered_names() {
    let (guard, registry) = fixture(Violation::Block, true);
    assert_eq!(
        guard.get_supported_event_hooks(),
        Some(vec![GuardrailEventHooks::PreCall])
    );
    let data = serde_json::from_str(TOOLS).unwrap();
    let error = guard.pre_call_hook(&data, &BTreeSet::new()).unwrap_err();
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
fn skips_registry_without_references(#[case] body: &str) {
    let (guard, registry) = fixture(Violation::Block, true);
    guard
        .pre_call_hook(&serde_json::from_str(body).unwrap(), &BTreeSet::new())
        .unwrap();
    assert_eq!(registry.0.load(Ordering::Relaxed), 0);
}

#[test]
fn default_off_runs_only_if_requested_and_not_suppressed() {
    let (guard, registry) = fixture(Violation::Block, false);
    let mut data = serde_json::from_str::<BTreeMap<String, GuardrailValue>>(TOOLS).unwrap();
    guard.pre_call_hook(&data, &BTreeSet::new()).unwrap();
    data.insert(
        "guardrails".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Text("gateway".to_owned())]),
    );
    guard
        .pre_call_hook(&data, &BTreeSet::from(["gateway".to_owned()]))
        .unwrap();
    assert_eq!(registry.0.load(Ordering::Relaxed), 0);
    assert!(matches!(
        guard.pre_call_hook(&data, &BTreeSet::new()),
        Err(GuardrailFailure::HttpObject { status: 400, .. })
    ));
    assert_eq!(registry.0.load(Ordering::Relaxed), 1);
}

#[test]
fn alert_logs_only_unknown_servers() {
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
    guard.pre_call_hook(&known, &BTreeSet::new()).unwrap();
    assert!(fs::read_to_string(file.path()).unwrap().is_empty());
    guard
        .pre_call_hook(&serde_json::from_str(TOOLS).unwrap(), &BTreeSet::new())
        .unwrap();
    let logs = fs::read_to_string(file.path()).unwrap();
    assert_eq!(logs.matches("WARN").count(), 1);
    assert!(logs.contains("Known, alpha/child, zulu."));
    assert_eq!(registry.0.load(Ordering::Relaxed), 2);
}

#[test]
fn registered_tool_passes_block_mode() {
    let (guard, registry) = fixture(Violation::Block, true);
    let data = serde_json::from_str(
        r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy/mcp/known"}]}"#,
    )
    .unwrap();
    guard.pre_call_hook(&data, &BTreeSet::new()).unwrap();
    assert_eq!(registry.0.load(Ordering::Relaxed), 1);
}
