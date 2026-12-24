use std::fs;
use std::path::PathBuf;

use betterlite_server_management::proxy_request_contracts::user::NewUserTeams;
use rstest::rstest;

use super::super::decode::{SignupDefaults, SignupKind, decode_signup_defaults};
use super::super::user_defaults::SignupRole;

#[test]
fn defaults_and_team_union() {
    let SignupDefaults::User(user) = decode_signup_defaults(b"{}", SignupKind::User).unwrap()
    else {
        panic!("user record")
    };
    assert_eq!(user.user_role, SignupRole::InternalUserViewer);
    assert_eq!(user.max_budget, None);
    assert_eq!(user.budget_duration, None);
    assert_eq!(user.models, None);
    assert_eq!(user.teams, None);
    let SignupDefaults::Team(team) = decode_signup_defaults(b"{}", SignupKind::Team).unwrap()
    else {
        panic!("team record")
    };
    assert!(team.models.is_empty());
    assert_eq!(team.organization_id, None);
}

#[rstest]
#[case::ids(r#"{"teams":[" a ","b"]}"#, false)]
#[case::records(
    r#"{"teams":[{"team_id":" a ","max_budget_in_team":0},{"team_id":"b"}]}"#,
    true
)]
fn team_union(#[case] body: &str, #[case] records: bool) {
    let SignupDefaults::User(user) =
        decode_signup_defaults(body.as_bytes(), SignupKind::User).unwrap()
    else {
        panic!("user record")
    };
    match user.teams.unwrap() {
        NewUserTeams::Ids(ids) => {
            assert!(!records);
            assert_eq!(ids, [" a ", "b"]);
        }
        NewUserTeams::Records(teams) => {
            assert!(records);
            assert_eq!(teams[0].team_id, " a ");
            assert_eq!(teams[0].max_budget_in_team.unwrap().0.to_string(), "0");
        }
    }
}

#[rstest]
#[case::mixed(r#"{"teams":["a",{"team_id":"b"}]}"#)]
#[case::role(r#"{"user_role":"org_admin"}"#)]
#[case::money(r#"{"max_budget":"NaN"}"#)]
#[case::overflow(r#"{"max_budget":1e100}"#)]
#[case::unknown(r#"{"unrecognized":true}"#)]
fn invalid_user(#[case] body: &str) {
    decode_signup_defaults(body.as_bytes(), SignupKind::User).unwrap_err();
}

#[rstest]
#[case::admin("proxy_admin")]
#[case::viewer("proxy_admin_viewer")]
#[case::internal("internal_user")]
#[case::internal_viewer("internal_user_viewer")]
fn accepted_roles(#[case] role: &str) {
    let body = format!(r#"{{"user_role":"{role}"}}"#);
    let decoded = decode_signup_defaults(body.as_bytes(), SignupKind::User).unwrap();
    assert!(serde_json::to_string(&decoded).unwrap().contains(role));
}

#[rstest]
fn replays_the_signup_defaults_corpus(#[files("fuzz/corpus/signup_defaults/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_signup_defaults(&bytes, SignupKind::User));
    drop(decode_signup_defaults(&bytes, SignupKind::Team));
}

#[test]
fn team_limits_are_i64() {
    decode_signup_defaults(b"{\"tpm_limit\":9223372036854775808}", SignupKind::Team).unwrap_err();
    decode_signup_defaults(b"{\"tpm_limit\":9223372036854775807}", SignupKind::Team).unwrap();
}

#[test]
fn parser_size_boundary_and_complete_document() {
    let mut bytes = b"{}".to_vec();
    bytes.resize(0x0010_0000, b' ');
    decode_signup_defaults(&bytes, SignupKind::User).unwrap();
    bytes.push(b' ');
    decode_signup_defaults(&bytes, SignupKind::User).unwrap_err();
    decode_signup_defaults(b"{}{}", SignupKind::Team).unwrap_err();
}

#[test]
fn field_defaults_and_permissions() {
    use super::super::record::record;
    use crate::settings_services::records::SettingsRecord as _;
    use betterlite_config::sections::settings::JsonValue;
    let user = decode_signup_defaults(b"{}", SignupKind::User).unwrap();
    let nullable = decode_signup_defaults(br#"{"user_role":null}"#, SignupKind::User).unwrap();
    assert_eq!(
        serde_json::to_string(&user).unwrap(),
        serde_json::to_string(&nullable).unwrap()
    );
    let descriptor = record(&user).unwrap();
    assert_eq!(
        descriptor.field_default("user_role"),
        Some(JsonValue::String("internal_user_viewer".to_owned()))
    );
    assert_eq!(descriptor.field_default("absent"), None);
    let team = decode_signup_defaults(
        br#"{"team_member_permissions":["/key/generate"],"max_budget":0.125}"#,
        SignupKind::Team,
    )
    .unwrap();
    let SignupDefaults::Team(params) = team else {
        panic!("team")
    };
    assert_eq!(params.max_budget.unwrap().to_string(), "0.125");
    assert_eq!(params.team_member_permissions.unwrap(), ["/key/generate"]);
    decode_signup_defaults(
        br#"{"team_member_permissions":["unknown"]}"#,
        SignupKind::Team,
    )
    .unwrap_err();
    decode_signup_defaults(br#"{"unrecognized":true}"#, SignupKind::Team).unwrap_err();
}
