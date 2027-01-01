use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use super::server_state;
use crate::app::pass_through::routes::deps::config::{FileEndpoints, NoTeams, file_endpoints};
use crate::app::pass_through::routes::deps::writes::Writer;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::ports::{
    ConfigEndpointsSource as _, GeneralSettingsReader as _, SettingsReadError, TeamLookup as _,
};
use crate::proxy_config_state::state::ProxyConfigState;

const DECLARED: &str = r#"[{"path": "/declared", "target": "http://declared.test"}]"#;

fn snapshot_with(general_settings: &str) -> ProxyConfigState {
    let mut config = ProxyConfigState::new(PathBuf::from("config.yaml"), false);
    let text = format!(r#"{{"general_settings": {general_settings}}}"#);
    config.replace_snapshot(&serde_json::from_str(&text).unwrap());
    config
}

#[rstest]
#[case::limited_caller(CallerAccess::Limited, SettingsReadError::NotAllowed)]
#[case::admin_without_a_database(CallerAccess::FullAdmin, SettingsReadError::Unavailable)]
#[case::viewer_without_a_database(CallerAccess::AdminView, SettingsReadError::Unavailable)]
#[tokio::test]
async fn settings_refuse_a_limited_caller_and_a_missing_database(
    #[case] access: CallerAccess,
    #[case] expected: SettingsReadError,
) {
    let state = server_state();
    let reader = Writer::new(state);
    let read = reader
        .general_setting("pass_through_endpoints", access)
        .await;
    assert_eq!(read, Err(expected));
}

#[test]
fn file_endpoints_read_the_resolved_general_settings_list() {
    let config = snapshot_with(&format!(r#"{{"pass_through_endpoints": {DECLARED}}}"#));
    let expected: Vec<JsonData> = serde_json::from_str(DECLARED).unwrap();
    assert_eq!(file_endpoints(&config), expected);
}

#[rstest]
#[case::no_general_settings_key("{}")]
#[case::null_list(r#"{"pass_through_endpoints": null}"#)]
#[case::not_a_list(r#"{"pass_through_endpoints": "/declared"}"#)]
fn file_endpoints_list_none_without_a_declared_list(#[case] general_settings: &str) {
    assert!(file_endpoints(&snapshot_with(general_settings)).is_empty());
}

#[test]
fn file_endpoints_list_none_without_general_settings() {
    let config = ProxyConfigState::new(PathBuf::from("config.yaml"), false);
    assert!(file_endpoints(&config).is_empty());
}

#[test]
fn the_file_source_hands_back_its_entries() {
    let entries: Vec<JsonData> = serde_json::from_str(DECLARED).unwrap();
    let source = FileEndpoints {
        entries: entries.clone(),
    };
    assert_eq!(source.configured_endpoints(), Some(entries.as_slice()));
}

#[tokio::test]
async fn no_team_is_ever_found() {
    assert_eq!(NoTeams.find_team_metadata("team-a").await.unwrap(), None);
}
