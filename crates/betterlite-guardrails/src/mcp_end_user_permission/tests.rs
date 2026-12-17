#![cfg(test)]

use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_end_users::object::EndUserObjectError;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use rstest::rstest;
use tempfile::NamedTempFile;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;

use super::McpEndUserPermission;
use super::init::initialize_mcp_end_user_permission;
use super::ports::{AccessGroupServers, EndUserPermissions};
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_base::inputs::GuardrailApiInputs;

const DIRECT: &str = r#"{"object_permission_id":"perm","mcp_servers":["git"]}"#;
const REQUEST: &str = r#"{"user_api_key_end_user_id":"sam"}"#;

#[rstest]
#[case::unset("", None, true)]
#[case::null(r#","default_on":null"#, None, true)]
#[case::enabled(r#","default_on":true"#, Some(true), true)]
#[case::disabled(r#","default_on":false"#, Some(false), false)]
fn initializer_keeps_name_mode_and_raw_default(
    #[case] field: &str,
    #[case] raw: Option<bool>,
    #[case] enabled: bool,
) {
    let body = format!(r#"{{"guardrail":"mcp_end_user_permission","mode":["pre_call"]{field}}}"#);
    let params = decode_litellm_params(body.as_bytes()).unwrap();
    assert_eq!(params.raw_default_on, raw);
    assert_eq!(params.base.fields.default_on, Some(raw.unwrap_or(false)));
    let args = initialize_mcp_end_user_permission(&params, Some("permissions"));
    assert_eq!(args.event_hook, params.mode);
    assert_eq!(args.guardrail_name, "permissions");
    assert_eq!(args.default_on, enabled);
    assert_eq!(
        initialize_mcp_end_user_permission(&params, None).guardrail_name,
        ""
    );
}

struct Users {
    calls: Mutex<Vec<String>>,
    answer: Answer,
}

enum Answer {
    Row(Box<LiteLLMEndUserTable>),
    NoRow,
    NoDatabase,
    Failure,
}

#[async_trait]
impl EndUserPermissions for Users {
    async fn end_user(
        &self,
        end_user_id: &str,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        self.calls.lock().unwrap().push(end_user_id.to_owned());
        match &self.answer {
            Answer::Row(row) => Ok(Some((**row).clone())),
            Answer::NoRow => Ok(None),
            Answer::NoDatabase => Err(EndUserObjectError::NoDatabase),
            Answer::Failure => {
                let error = serde_json::from_str::<String>("!").unwrap_err();
                Err(EndUserObjectError::CacheRead(PayloadError::Json(error)))
            }
        }
    }
}

#[derive(Default)]
struct Groups(Mutex<Vec<Vec<String>>>);

#[async_trait]
impl AccessGroupServers for Groups {
    async fn servers(&self, access_groups: &[String]) -> Vec<String> {
        self.0.lock().unwrap().push(access_groups.to_vec());
        if access_groups.iter().any(|name| name == "engineering") {
            vec!["wiki".to_owned(), "repo".to_owned()]
        } else {
            Vec::new()
        }
    }
}

fn row(permission: &str) -> Answer {
    let raw = format!(r#"{{"user_id":"sam","blocked":false,"object_permission":{permission}}}"#);
    Answer::Row(serde_json::from_str(&raw).unwrap())
}

fn fixture(answer: Answer) -> (McpEndUserPermission, Arc<Users>, Arc<Groups>) {
    let users = Arc::new(Users {
        calls: Mutex::default(),
        answer,
    });
    let groups = Arc::new(Groups::default());
    let guard =
        McpEndUserPermission::new(Arc::<Users>::clone(&users), Arc::<Groups>::clone(&groups));
    (guard, users, groups)
}

fn capture() -> (NamedTempFile, DefaultGuard) {
    let file = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .with_writer(file.reopen().unwrap())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    (file, set_default(subscriber))
}

#[test]
fn exposes_pre_call_and_config_model() {
    let (file, _log) = capture();
    let (guard, _, _) = fixture(Answer::NoRow);
    assert_eq!(
        guard.get_supported_event_hooks(),
        Some(vec![GuardrailEventHooks::PreCall])
    );
    let expected = serde_json::from_str::<GuardrailValue>(
        r#"{"model":"MCPEndUserPermissionGuardrailConfigModel","ui_friendly_name":"MCP End User Permission"}"#
    ).unwrap();
    assert_eq!(guard.get_config_model(), Some(expected));
    assert!(
        fs::read_to_string(file.path())
            .unwrap()
            .contains("initialized")
    );
}

#[rstest]
#[case::top(
    r#"{"user_api_key_end_user_id":"sam","litellm_metadata":{"user_api_key_end_user_id":"other"}}"#
)]
#[case::litellm(r#"{"litellm_metadata":{"user_api_key_end_user_id":"sam"},"metadata":{"user_api_key_end_user_id":"other"}}"#)]
#[case::chat(r#"{"metadata":{"user_api_key_end_user_id":"sam"}}"#)]
#[case::fallback(r#"{"user_api_key_end_user_id":"","litellm_metadata":null,"metadata":{"user_api_key_end_user_id":"sam"}}"#)]
#[tokio::test]
async fn filters_by_resolved_identity(#[case] data: &str) {
    let (guard, users, _) = fixture(row(DIRECT));
    let inputs = serde_json::from_str(
        r#"{"texts":["keep"],"tools":[
        {"type":"function","function":{"name":"git-read-more","description":"keep"}},
        {"type":"custom","name":"github-read"},
        {"type":"custom","name":"git-read","function":{"name":"wiki-read"}},
        {"type":"function","function":{"name":"local"}}
    ]}"#,
    )
    .unwrap();
    let mut request = serde_json::from_str(data).unwrap();
    let result = guard
        .apply_guardrail(inputs, &mut request, GuardrailInputType::Request, None)
        .await
        .unwrap();
    let expected = serde_json::from_str::<GuardrailApiInputs>(
        r#"{"texts":["keep"],"tools":[
        {"type":"function","function":{"name":"git-read-more","description":"keep"}},
        {"type":"function","function":{"name":"local"}}
    ]}"#,
    )
    .unwrap();
    assert_eq!(result, expected);
    assert_eq!(users.calls.lock().unwrap().as_slice(), ["sam"]);
}

#[rstest]
#[case::response(GuardrailInputType::Response, REQUEST)]
#[case::missing(GuardrailInputType::Request, "{}")]
#[case::empty(GuardrailInputType::Request, r#"{"user_api_key_end_user_id":""}"#)]
#[tokio::test]
async fn skips_lookup(#[case] side: GuardrailInputType, #[case] data: &str) {
    let (guard, users, _) = fixture(row(DIRECT));
    let inputs = serde_json::from_str::<GuardrailApiInputs>(
        r#"{"tools":[{"type":"function","name":"wiki-read"}]}"#,
    )
    .unwrap();
    let mut request = serde_json::from_str(data).unwrap();
    let result = guard
        .apply_guardrail(inputs.clone(), &mut request, side, None)
        .await
        .unwrap();
    assert_eq!(result, inputs);
    assert!(users.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::no_database(Answer::NoDatabase, false)]
#[case::no_identity(Answer::NoRow, false)]
#[case::no_permission(row("null"), false)]
#[case::empty(
    row(r#"{"object_permission_id":"p","mcp_servers":[],"mcp_access_groups":[]}"#),
    false
)]
#[case::null_lists(
    row(r#"{"object_permission_id":"p","mcp_servers":null,"mcp_access_groups":null}"#),
    false
)]
#[case::failed(Answer::Failure, true)]
#[tokio::test]
async fn lookup_boundary(#[case] answer: Answer, #[case] warning: bool) {
    let (guard, users, groups) = fixture(answer);
    let (file, _log) = capture();
    let inputs = serde_json::from_str::<GuardrailApiInputs>(
        r#"{"tools":[{"type":"custom","name":"other-read"}]}"#,
    )
    .unwrap();
    let mut request = serde_json::from_str(REQUEST).unwrap();
    let result = guard
        .apply_guardrail(
            inputs.clone(),
            &mut request,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result, inputs);
    assert_eq!(users.calls.lock().unwrap().as_slice(), ["sam"]);
    assert!(groups.0.lock().unwrap().is_empty());
    let logs = fs::read_to_string(file.path()).unwrap();
    assert_eq!(logs.contains("WARN"), warning);
    assert_eq!(logs.contains("sam"), warning);
    assert_eq!(logs.contains("cached end-user row"), warning);
}

#[rstest]
#[case::missing("{}")]
#[case::empty(r#"{"tools":[]}"#)]
#[tokio::test]
async fn no_tools_skips_expansion_after_lookup(#[case] body: &str) {
    let (guard, users, groups) = fixture(row(DIRECT));
    let inputs = serde_json::from_str::<GuardrailApiInputs>(body).unwrap();
    let mut request = serde_json::from_str(REQUEST).unwrap();
    let result = guard
        .apply_guardrail(
            inputs.clone(),
            &mut request,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result, inputs);
    assert_eq!(users.calls.lock().unwrap().as_slice(), ["sam"]);
    assert!(groups.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unions_direct_and_group_servers_and_logs_removals() {
    let permissions = row(
        r#"{"object_permission_id":"p","mcp_servers":["git","wiki"],"mcp_access_groups":["engineering","support"]}"#,
    );
    let (guard, _, groups) = fixture(permissions);
    let mut tools = serde_json::from_str::<Vec<GuardrailValue>>(
        r#"[
        {"name":"repo-list","input_schema":{}},{"name":"my-github-read"},
        {"function":{"name":""},"name":"wiki-read"},{"name":"git-"},
        {"name":"local"},{"function":{},"name":"bad-read"},null,{"type":"search"},
        {"function":"unknown"},{"name":"-read"}
    ]"#,
    )
    .unwrap();
    let (file, _log) = capture();
    guard
        .filter_tools(Some(&mut tools), &serde_json::from_str(REQUEST).unwrap())
        .await;
    assert_eq!(
        *groups.0.lock().unwrap(),
        vec![vec!["engineering", "support"]]
    );
    let expected = serde_json::from_str::<Vec<GuardrailValue>>(
        r#"[
        {"name":"repo-list","input_schema":{}},{"function":{"name":""},"name":"wiki-read"},
        {"name":"git-"},{"name":"local"},null,{"type":"search"},{"function":"unknown"}
    ]"#,
    )
    .unwrap();
    assert_eq!(tools, expected);
    let logs = fs::read_to_string(file.path()).unwrap();
    assert_eq!(logs.matches("WARN").count(), 3);
    assert!(logs.contains("server=my"));
    assert!(logs.contains("restricted"));
    assert!(logs.contains("removed 3"));
    assert!(logs.contains(r#"["my-github-read", "bad-read", "-read"]"#));
}

#[tokio::test]
async fn unmatched_group_denies_all_prefixed_tools() {
    let (guard, _, _) = fixture(row(
        r#"{"object_permission_id":"p","mcp_access_groups":["unknown"]}"#,
    ));
    let mut tools =
        serde_json::from_str::<Vec<GuardrailValue>>(r#"[{"name":"wiki-find"}]"#).unwrap();
    guard
        .filter_tools(Some(&mut tools), &serde_json::from_str(REQUEST).unwrap())
        .await;
    assert!(tools.is_empty());
}

#[tokio::test]
async fn no_removals_skip_summary() {
    let (guard, _, groups) = fixture(row(DIRECT));
    let mut tools =
        serde_json::from_str::<Vec<GuardrailValue>>(r#"[{"name":"git-find"}]"#).unwrap();
    let (file, _log) = capture();
    guard
        .filter_tools(Some(&mut tools), &serde_json::from_str(REQUEST).unwrap())
        .await;
    assert_eq!(tools.len(), 1);
    assert_eq!(*groups.0.lock().unwrap(), vec![Vec::<String>::new()]);
    let logs = fs::read_to_string(file.path()).unwrap();
    assert!(!logs.contains("removed"));
    assert!(!logs.contains("WARN"));
}

#[tokio::test]
async fn direct_grant_only_keeps_exact_server_prefixes() {
    let (guard, users, _) = fixture(row(DIRECT));
    let inputs = serde_json::from_str(
        r#"{"tools":[
            {"type":"custom","name":"github-run","function":{"name":""}},
            {"type":"custom","name":"git-run"},
            {"type":"function","function":{"name":"GIT-run"}},
            {"type":"custom","name":"git-run"}
        ]}"#,
    )
    .unwrap();
    let mut request = serde_json::from_str(REQUEST).unwrap();
    let result = guard
        .apply_guardrail(inputs, &mut request, GuardrailInputType::Request, None)
        .await
        .unwrap();
    let expected = serde_json::from_str::<GuardrailApiInputs>(
        r#"{"tools":[{"type":"custom","name":"git-run"},{"type":"custom","name":"git-run"}]}"#,
    )
    .unwrap();
    assert_eq!(result, expected);
    assert_eq!(users.calls.lock().unwrap().as_slice(), ["sam"]);
}
