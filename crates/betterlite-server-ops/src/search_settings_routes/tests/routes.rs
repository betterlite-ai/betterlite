#![cfg(test)]
use super::super::decode::SearchKind;
use super::support::{ReloadSpy, get, send, state};
use crate::{
    config_overlay_port::ConfigOverlayPortError,
    signup_defaults_routes::testing::{Fixture, Observations},
};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    sync::{Arc, Mutex},
};

#[rstest]
#[case::semantic(SearchKind::Semantic)]
#[case::web(SearchKind::WebSearch)]
#[case::tool(SearchKind::ToolSearch)]
#[tokio::test]
async fn reload_database_unavailable_gets(#[case] kind: SearchKind) {
    let fake = Arc::new(Fixture {
        failure: Some(ConfigOverlayPortError::DatabaseUnavailable),
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = get(&fake, kind).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"]["type"], "no_db_connection");
    assert_eq!(body["error"]["param"], "None");
    assert_eq!(body["error"]["code"], "503");
}
#[rstest]
#[case::semantic_reload(SearchKind::Semantic, ConfigOverlayPortError::Reload)]
#[case::web_reload(SearchKind::WebSearch, ConfigOverlayPortError::Reload)]
#[case::tool_reload(SearchKind::ToolSearch, ConfigOverlayPortError::Reload)]
#[case::semantic_pass(SearchKind::Semantic, ConfigOverlayPortError::PassThrough)]
#[case::web_pass(SearchKind::WebSearch, ConfigOverlayPortError::PassThrough)]
#[case::tool_pass(SearchKind::ToolSearch, ConfigOverlayPortError::PassThrough)]
#[tokio::test]
async fn reload_failure_gets(#[case] kind: SearchKind, #[case] failure: ConfigOverlayPortError) {
    let fake = Arc::new(Fixture {
        failure: Some(failure),
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = get(&fake, kind).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(
            r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
        )
        .unwrap()
    );
}

#[rstest]
#[case::saved_off_live_on(r#"{"enabled":false}"#, true, false)]
#[case::saved_on_live_off(r#"{"enabled":true}"#, false, true)]
#[case::missing_live_on("{}", true, true)]
#[case::missing_live_off("{}", false, false)]
#[case::nonmapping("[]", true, true)]
#[case::null_block("null", true, true)]
#[tokio::test]
async fn saved_and_live_activation(
    #[case] stored: &str,
    #[case] active: bool,
    #[case] enabled: bool,
) {
    let fake = Arc::new(Fixture {
        config: serde_json::from_str(&format!(
            r#"{{"litellm_settings":{{"websearch_interception_params":{stored}}}}}"#
        ))
        .unwrap(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let reload = Arc::new(ReloadSpy::default());
    let (status, body) = send(
        &fake,
        state(&fake, &reload, active),
        SearchKind::WebSearch,
        None,
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["values"]["enabled"], enabled);
    assert_eq!(body["active_on_this_pod"], active);
    assert_eq!(body["values"]["max_agentic_loops"], JsonValue::Null);
}

#[tokio::test]
async fn stored_null_flag_never_falls_back() {
    let fake = Arc::new(Fixture {
        config: serde_json::from_str(
            r#"{"litellm_settings":{"websearch_interception_params":{"enabled":null}}}"#,
        )
        .unwrap(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let reload = Arc::new(ReloadSpy::default());
    let (status, _) = send(
        &fake,
        state(&fake, &reload, true),
        SearchKind::WebSearch,
        None,
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, 500);
}

#[rstest]
#[case::semantic(SearchKind::Semantic, false, 1)]
#[case::web(SearchKind::WebSearch, false, 1)]
#[case::tool(SearchKind::ToolSearch, false, 0)]
#[case::semantic_failure(SearchKind::Semantic, true, 1)]
#[case::web_failure(SearchKind::WebSearch, true, 1)]
#[tokio::test]
async fn saves_replace_and_reload_best_effort(
    #[case] kind: SearchKind,
    #[case] fail: bool,
    #[case] count: usize,
) {
    let fake = Arc::new(Fixture {
        config: serde_json::from_str(&format!(
            r#"{{"litellm_settings":{{"{}":{{"unknown":true,"top_k":88}}}}}}"#,
            kind.setting().as_str()
        ))
        .unwrap(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let reload = Arc::new(ReloadSpy {
        calls: Mutex::new(Vec::new()),
        fail,
    });
    let (status, body) = send(
        &fake,
        state(&fake, &reload, false),
        kind,
        Some("{}"),
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["message"], kind.message());
    assert_eq!(body["status"], "success");
    assert!(body["settings"].get("unknown").is_none());
    assert_ne!(body["settings"]["top_k"], 88_i64);
    assert_eq!(reload.calls.lock().unwrap().len(), count);
    assert_eq!(
        *fake.observed.events.lock().unwrap(),
        ["reload", "publish", "save", "audit"]
    );
    assert_eq!(
        fake.observed.runtime.lock().unwrap().as_ref(),
        Some(&body["settings"])
    );
    assert_eq!(
        fake.observed
            .saved
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get(kind.setting().as_str()),
        Some(&body["settings"])
    );
}

#[rstest]
#[case::semantic(SearchKind::Semantic)]
#[case::web(SearchKind::WebSearch)]
#[case::tool(SearchKind::ToolSearch)]
#[tokio::test]
async fn auth_roles_and_missing_database(#[case] kind: SearchKind) {
    let fake = Arc::new(Fixture::default());
    let reload = Arc::new(ReloadSpy::default());
    let (unauthenticated, _) = send(&fake, state(&fake, &reload, false), kind, None, None).await;
    assert_eq!(unauthenticated, 401);
    let mut viewer = master_caller();
    viewer.principal.roles = vec![Role::PlatformViewer];
    viewer.principal.source_key.0 = None;
    let (forbidden, body) = send(
        &fake,
        state(&fake, &reload, false),
        kind,
        Some("{}"),
        Some(viewer),
    )
    .await;
    assert_eq!(forbidden, 403);
    assert_eq!(body["detail"], kind.forbidden());
    let mut absent = state(&fake, &reload, false);
    absent.database = None;
    let (missing, detail) = send(&fake, absent, kind, None, Some(master_caller())).await;
    assert_eq!(missing, 500);
    let message = "Database not connected. Please connect a database.";
    assert_eq!(
        if kind == SearchKind::ToolSearch {
            &detail["detail"]
        } else {
            &detail["detail"]["error"]
        },
        message
    );
    assert!(fake.observed.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::save_failure(true)]
#[case::disabled_storage(false)]
#[tokio::test]
async fn unsuccessful_saves_never_reload(#[case] fail_save: bool) {
    let fake = Arc::new(Fixture {
        fail_save,
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        postgres: None,
        observed: Observations::default(),
    });
    let reload = Arc::new(ReloadSpy::default());
    let mut configured = state(&fake, &reload, false);
    let mut snapshot = configured.config.settings_snapshot().await;
    snapshot.store_model_in_db = fail_save;
    configured.config = Arc::new(snapshot);
    let (status, _) = send(
        &fake,
        configured,
        SearchKind::Semantic,
        Some("{}"),
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, 500);
    assert!(reload.calls.lock().unwrap().is_empty());
    assert!(fake.observed.audits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn file_save_without_database_skips_reinitialization() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    let fake = Arc::new(Fixture::default());
    let reload = Arc::new(ReloadSpy::default());
    let mut configured = state(&fake, &reload, false);
    configured.database = None;
    let mut snapshot = configured.config.settings_snapshot().await;
    snapshot.config_file_path = path.clone();
    configured.config = Arc::new(snapshot);
    let (status, _) = send(
        &fake,
        configured,
        SearchKind::Semantic,
        Some("{}"),
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .contains("mcp_semantic_tool_filter")
    );
    assert!(reload.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::semantic(SearchKind::Semantic, "MCP Semantic Filter", "MCP semantic filter")]
#[case::web(
    SearchKind::WebSearch,
    "Web search interception",
    "web search interception"
)]
#[case::tool(SearchKind::ToolSearch, "MCP tool search", "MCP tool search")]
fn endpoint_messages(#[case] kind: SearchKind, #[case] title: &str, #[case] subject: &str) {
    assert_eq!(
        kind.message(),
        format!(
            "{title} settings updated successfully. Changes will be applied across all pods within 10 seconds."
        )
    );
    assert_eq!(
        kind.forbidden(),
        format!("Only proxy admins can update {subject} settings.")
    );
}

#[rstest]
#[case::semantic(SearchKind::Semantic)]
#[case::web(SearchKind::WebSearch)]
#[case::tool(SearchKind::ToolSearch)]
#[tokio::test]
async fn anonymous_patches_do_not_decode_or_save(#[case] kind: SearchKind) {
    let fake = Arc::new(Fixture::default());
    let reload = Arc::new(ReloadSpy::default());
    let (status, _) = send(&fake, state(&fake, &reload, false), kind, Some("{"), None).await;
    assert_eq!(status, 401);
    assert!(fake.observed.events.lock().unwrap().is_empty());
}
