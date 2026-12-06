mod postgres;
mod support;

use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::team_access::error::TeamAccessError;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::team_fields::rows::TeamEditAccess;
use crate::team_info::{
    DATABASE_NOT_CONNECTED, MemberBudgetSource, MembershipError, TeamInfoError, TeamInfoRowError,
};

use support::{
    FakeStore, FixedSpends, OrgRolesFake, StoreCall, access, auth, budget, data, group, membership,
    run, run_with_cache, settings, token, user_row,
};

const ADMIN: &str = r#"{"user_role":"proxy_admin","user_id":"admin"}"#;
const SIMPLE_TEAM: &str = r#"{"team_id":"t1"}"#;
const TEAM_AND_ORGANIZATION: &str = r#"{"team_id":"t1","organization_id":"org1","litellm_organization_table":{"organization_id":"org1","models":["gpt-4"]}}"#;

#[tokio::test]
async fn missing_database() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let error = run(
        None,
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect_err("no database is a 500");
    assert_eq!(error.status(), 500);
    let exception = error.into_proxy_exception();
    assert_eq!(exception.message, DATABASE_NOT_CONNECTED);
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "500");
}

#[tokio::test]
async fn missing_team_id() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(SIMPLE_TEAM)),
        ..FakeStore::default()
    };
    let error = run(
        Some(&store),
        None,
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect_err("no team id is a 422");
    assert_eq!(error.status(), 422);
    assert!(store.calls().is_empty());
    let exception = error.into_proxy_exception();
    assert_eq!(
        exception.message,
        "Malformed request. No team id passed in."
    );
    assert_eq!(exception.code, "422");
}

#[tokio::test]
async fn positive_key_limit() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(SIMPLE_TEAM)),
        keys: vec![token(r#"{"token":"k1","team_id":"t1"}"#)],
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        Some(3),
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("a positive limit reads the team");
    assert_eq!(response.keys.len(), 1);
    let unlimited = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("an absent limit reads the team");
    assert_eq!(unlimited.keys.len(), 1);
    let limits: Vec<Option<i64>> = store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            StoreCall::Keys(team_id, limit) => {
                assert_eq!(team_id, "t1");
                Some(limit)
            }
            StoreCall::Team(_)
            | StoreCall::Memberships(_)
            | StoreCall::Budget(_)
            | StoreCall::Users(_)
            | StoreCall::AccessGroups(_) => None,
        })
        .collect();
    assert_eq!(limits, [Some(3), None]);
}

#[rstest]
#[case::missing_team(false)]
#[case::lookup_exception(true)]
#[tokio::test]
async fn lookup_failure_404(#[case] fails: bool) {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team_fails: fails,
        ..FakeStore::default()
    };
    let error = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect_err("a missing or failed team read is a 404");
    assert_eq!(error.status(), 404);
    assert!(store.calls().contains(&StoreCall::Team("t1".to_owned())));
    let exception = error.into_proxy_exception();
    assert_eq!(exception.message, "Team not found, passed team id: t1.");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "404");
}

#[derive(Clone, Copy)]
enum ExpectedAccess {
    Allowed,
    Denied { status: u16, message: &'static str },
}

fn roster_team() -> &'static str {
    r#"{"team_id":"t1","members_with_roles":[{"user_id":"u1","role":"user"}]}"#
}

#[tokio::test]
async fn membership_identity_matrix() {
    let cases = vec![
        (
            "proxy admin",
            ADMIN,
            SIMPLE_TEAM,
            &[][..],
            ExpectedAccess::Allowed,
        ),
        (
            "proxy admin viewer",
            r#"{"user_role":"proxy_admin_viewer","user_id":"viewer"}"#,
            SIMPLE_TEAM,
            &[][..],
            ExpectedAccess::Allowed,
        ),
        (
            "matching team key",
            r#"{"team_id":"t1"}"#,
            SIMPLE_TEAM,
            &[][..],
            ExpectedAccess::Allowed,
        ),
        (
            "other team key",
            r#"{"team_id":"t2"}"#,
            SIMPLE_TEAM,
            &[][..],
            ExpectedAccess::Denied {
                status: 403,
                message: "Team key for team=t2 not authorized to access this team=t1",
            },
        ),
        (
            "anonymous key",
            r#"{"api_key":"sk-anonymous"}"#,
            SIMPLE_TEAM,
            &[][..],
            ExpectedAccess::Denied {
                status: 403,
                message: "API key not authorized to access this team=t1. No user_id or team_id associated with this key.",
            },
        ),
        (
            "roster member",
            r#"{"user_id":"u1"}"#,
            roster_team(),
            &[][..],
            ExpectedAccess::Allowed,
        ),
        (
            "organization admin",
            r#"{"user_id":"u1"}"#,
            TEAM_AND_ORGANIZATION,
            &[("u1", "org1")][..],
            ExpectedAccess::Allowed,
        ),
        (
            "outsider",
            r#"{"user_id":"u9"}"#,
            roster_team(),
            &[][..],
            ExpectedAccess::Denied {
                status: 403,
                message: "User=u9 not authorized to access this team=t1",
            },
        ),
    ];
    for (name, caller_json, team_json, admins, expected) in cases {
        let caller = auth(caller_json);
        let roles = OrgRolesFake::new(admins);
        let team_access = access(&roles);
        let general_settings = settings(None);
        let store = FakeStore {
            team: Some(data(team_json)),
            ..FakeStore::default()
        };
        let outcome = run(
            Some(&store),
            Some("t1"),
            None,
            &caller,
            &team_access,
            &general_settings,
        )
        .await;
        match (outcome, expected) {
            (Ok(_), ExpectedAccess::Allowed) => {}
            (Ok(response), ExpectedAccess::Denied { .. }) => {
                panic!(
                    "{name}: expected a denial, got {} keys",
                    response.keys.len()
                );
            }
            (Err(error), ExpectedAccess::Allowed) => {
                panic!(
                    "{name}: expected access, got {} ({})",
                    error.status(),
                    error.proxy_message()
                );
            }
            (Err(error), ExpectedAccess::Denied { status, message }) => {
                assert_eq!(error.status(), status, "{name}");
                assert_eq!(error.proxy_message(), message, "{name}");
            }
        }
    }
}

#[rstest]
#[case::parent_models("proxy", TEAM_AND_ORGANIZATION, Some(&["gpt-4"][..]))]
#[case::organization_without_models(
    "proxy",
    r#"{"team_id":"t1","organization_id":"org1","litellm_organization_table":{"organization_id":"org1"}}"#,
    Some(&[][..])
)]
#[case::no_organization("proxy", SIMPLE_TEAM, None)]
#[case::non_admin_hides_models("roster", TEAM_AND_ORGANIZATION, None)]
#[tokio::test]
async fn parent_model_disclosure(
    #[case] caller_json: &str,
    #[case] team_json: &str,
    #[case] expected: Option<&[&str]>,
) {
    let caller = if caller_json == "proxy" {
        auth(ADMIN)
    } else {
        auth(r#"{"team_id":"t1"}"#)
    };
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(team_json)),
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    let actual: Option<Vec<&str>> = response
        .team_info
        .organization_models
        .as_ref()
        .map(|models| models.iter().map(String::as_str).collect());
    assert_eq!(actual.as_deref(), expected);
}

#[rstest]
#[case::proxy_admin(ADMIN, SIMPLE_TEAM, &[][..], None, TeamEditAccess::Unrestricted)]
#[case::organization_admin(
    r#"{"user_id":"u1"}"#,
    TEAM_AND_ORGANIZATION,
    &[("u1", "org1")][..],
    None,
    TeamEditAccess::Unrestricted
)]
#[case::team_admin_fields(
    r#"{"user_id":"u1"}"#,
    r#"{"team_id":"t1","members_with_roles":[{"user_id":"u1","role":"admin"}]}"#,
    &[][..],
    Some(r#"["tpm_limit","max_budget"]"#),
    TeamEditAccess::TeamAdmin {
        editable_fields: vec![String::from("max_budget"), String::from("tpm_limit")],
    }
)]
#[case::team_admin_disabled(
    r#"{"user_id":"u1"}"#,
    r#"{"team_id":"t1","members_with_roles":[{"user_id":"u1","role":"admin"}]}"#,
    &[][..],
    None,
    TeamEditAccess::TeamAdminDisabled
)]
#[case::plain_member(
    r#"{"user_id":"u1"}"#,
    r#"{"team_id":"t1","members_with_roles":[{"user_id":"u1","role":"user"}]}"#,
    &[][..],
    Some(r#"["tpm_limit"]"#),
    TeamEditAccess::None
)]
#[tokio::test]
async fn caller_edit_access_projection(
    #[case] caller_json: &str,
    #[case] team_json: &str,
    #[case] admins: &[(&str, &str)],
    #[case] editable: Option<&str>,
    #[case] expected: TeamEditAccess,
) {
    let caller = auth(caller_json);
    let roles = OrgRolesFake::new(admins);
    let team_access = access(&roles);
    let general_settings = settings(editable);
    let store = FakeStore {
        team: Some(data(team_json)),
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    assert_eq!(response.team_info.caller_edit_access, expected);
}

#[tokio::test]
async fn key_collection_projection() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(SIMPLE_TEAM)),
        keys: vec![
            token(
                r#"{"token":"hashed-a","team_id":"t1","user_id":"u1","budget_id":"b1","key_alias":"first","spend":1.5}"#,
            ),
            token(
                r#"{"token":"hashed-b","team_id":"t1","expires":"2020-01-01T00:00:00Z","spend":0}"#,
            ),
        ],
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    assert_eq!(response.keys.len(), 2);
    let serialized: Vec<serde_json::Value> = response
        .keys
        .iter()
        .map(|key| serde_json::to_value(key).expect("the key row serializes"))
        .collect();
    assert_eq!(
        serialized[0]
            .get("token")
            .and_then(serde_json::Value::as_str),
        Some("hashed-a")
    );
    assert_eq!(
        serialized[0]
            .get("user_id")
            .and_then(serde_json::Value::as_str),
        Some("u1")
    );
    assert_eq!(
        serialized[0]
            .get("team_id")
            .and_then(serde_json::Value::as_str),
        Some("t1")
    );
    assert_eq!(
        serialized[0]
            .get("budget_id")
            .and_then(serde_json::Value::as_str),
        Some("b1")
    );
    assert_eq!(
        serialized[1]
            .get("token")
            .and_then(serde_json::Value::as_str),
        Some("hashed-b")
    );
    assert_eq!(
        store
            .calls()
            .into_iter()
            .filter(|call| matches!(call, StoreCall::Keys(_, _)))
            .count(),
        1
    );
}

#[rstest]
#[case::found(
    r#"{"team_member_budget_id":"b1"}"#,
    Some("b1"),
    false,
    Some("b1"),
    &["b1"][..],
    MemberBudgetSource::TeamDefault
)]
#[case::empty_string_found(
    r#"{"team_member_budget_id":""}"#,
    Some(""),
    false,
    Some(""),
    &[""][..],
    MemberBudgetSource::TeamDefault
)]
#[case::missing(
    r#"{"team_member_budget_id":"b1"}"#,
    None,
    false,
    None,
    &["b1"][..],
    MemberBudgetSource::NoBudget
)]
#[case::lookup_error(
    r#"{"team_member_budget_id":"b1"}"#,
    Some("b1"),
    true,
    None,
    &["b1"][..],
    MemberBudgetSource::NoBudget
)]
#[case::non_string(
    r#"{"team_member_budget_id":7}"#,
    None,
    false,
    None,
    &[][..],
    MemberBudgetSource::NoBudget
)]
#[case::absent("{}", None, false, None, &[][..], MemberBudgetSource::NoBudget)]
#[tokio::test]
async fn default_budget_found_missing_error(
    #[case] metadata: &str,
    #[case] fixture_budget: Option<&str>,
    #[case] budget_fails: bool,
    #[case] expected_table: Option<&str>,
    #[case] expected_lookups: &[&str],
    #[case] expected_source: MemberBudgetSource,
) {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let mut budgets = BTreeMap::new();
    if let Some(budget_id) = fixture_budget {
        budgets.insert(
            budget_id.to_owned(),
            budget(&format!(
                r#"{{"budget_id":"{budget_id}","created_at":"2024-01-01T00:00:00Z"}}"#
            )),
        );
    }
    let store = FakeStore {
        team: Some(data(&format!(
            r#"{{"team_id":"t1","metadata":{metadata}}}"#
        ))),
        budgets,
        budget_fails,
        memberships: vec![membership(r#"{"user_id":"u1","team_id":"t1"}"#)],
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("a failed budget read keeps the team");
    let table_id = response
        .team_info
        .team_member_budget_table
        .as_ref()
        .and_then(|table| table.budget.budget_id.as_deref());
    assert_eq!(table_id, expected_table);
    let lookups: Vec<String> = store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            StoreCall::Budget(budget_id) => Some(budget_id),
            StoreCall::Team(_)
            | StoreCall::Keys(_, _)
            | StoreCall::Memberships(_)
            | StoreCall::Users(_)
            | StoreCall::AccessGroups(_) => None,
        })
        .collect();
    let expected_lookups: Vec<String> = expected_lookups
        .iter()
        .map(|budget_id| (*budget_id).to_owned())
        .collect();
    assert_eq!(lookups, expected_lookups);
    assert_eq!(response.team_memberships[0].budget_source, expected_source);
}

#[tokio::test]
async fn membership_budget_sources() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let memberships = vec![
        membership(r#"{"user_id":"u1","team_id":"t1"}"#),
        membership(r#"{"user_id":"u2","team_id":"t1","budget_id":"b1"}"#),
        membership(r#"{"user_id":"u3","team_id":"t1","budget_id":"custom"}"#),
    ];
    let budgets = BTreeMap::from([(
        String::from("b1"),
        budget(r#"{"budget_id":"b1","created_at":"2024-01-01T00:00:00Z"}"#),
    )]);
    let active = FakeStore {
        team: Some(data(
            r#"{"team_id":"t1","metadata":{"team_member_budget_id":"b1"}}"#,
        )),
        memberships: memberships.clone(),
        budgets,
        ..FakeStore::default()
    };
    let response = run(
        Some(&active),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    let sources: Vec<MemberBudgetSource> = response
        .team_memberships
        .iter()
        .map(|membership| membership.budget_source)
        .collect();
    assert_eq!(
        sources,
        [
            MemberBudgetSource::TeamDefault,
            MemberBudgetSource::TeamDefault,
            MemberBudgetSource::Custom,
        ]
    );
    let inactive = FakeStore {
        team: Some(data(
            r#"{"team_id":"t1","metadata":{"team_member_budget_id":"b1"}}"#,
        )),
        memberships,
        ..FakeStore::default()
    };
    let response = run(
        Some(&inactive),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    let sources: Vec<MemberBudgetSource> = response
        .team_memberships
        .iter()
        .map(|membership| membership.budget_source)
        .collect();
    assert_eq!(
        sources,
        [
            MemberBudgetSource::NoBudget,
            MemberBudgetSource::Custom,
            MemberBudgetSource::Custom,
        ]
    );
}

fn groups_fixture() -> BTreeMap<String, betterlite_db::resource_rows::access_group::AccessGroupTable>
{
    BTreeMap::from([
        (
            String::from("g1"),
            group(
                r#"{"access_group_id":"g1","access_group_name":"one","access_model_names":["m1","m2"],"access_mcp_server_ids":["s1"],"access_agent_ids":["a1","a2"]}"#,
            ),
        ),
        (
            String::from("g2"),
            group(
                r#"{"access_group_id":"g2","access_group_name":"two","access_model_names":["m2","m3"],"access_mcp_server_ids":["s2"],"access_agent_ids":["a1"]}"#,
            ),
        ),
    ])
}

#[tokio::test]
async fn group_union_and_detail_order() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(
            r#"{"team_id":"t1","access_group_ids":["g2","g1","g2"]}"#,
        )),
        groups: groups_fixture(),
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    let info = &response.team_info;
    assert_eq!(
        info.access_group_models.as_deref(),
        Some(&[String::from("m1"), String::from("m2"), String::from("m3")][..])
    );
    assert_eq!(
        info.access_group_mcp_server_ids.as_deref(),
        Some(&[String::from("s1"), String::from("s2")][..])
    );
    assert_eq!(
        info.access_group_agent_ids.as_deref(),
        Some(&[String::from("a1"), String::from("a2")][..])
    );
    let details = info
        .access_group_details
        .as_ref()
        .expect("the details are resolved");
    let ids: Vec<&str> = details
        .iter()
        .map(|detail| detail.access_group_id.as_str())
        .collect();
    assert_eq!(ids, ["g2", "g1"]);
    assert!(store.calls().contains(&StoreCall::AccessGroups(vec![
        String::from("g2"),
        String::from("g1"),
        String::from("g2"),
    ])));
}

#[tokio::test]
async fn unknown_group_omitted() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(
            r#"{"team_id":"t1","access_group_ids":["ghost","g1"]}"#,
        )),
        groups: groups_fixture(),
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    let details = response
        .team_info
        .access_group_details
        .as_ref()
        .expect("the known group is resolved");
    let ids: Vec<&str> = details
        .iter()
        .map(|detail| detail.access_group_id.as_str())
        .collect();
    assert_eq!(ids, ["g1"]);
    assert_eq!(
        response.team_info.access_group_models.as_deref(),
        Some(&[String::from("m1"), String::from("m2")][..])
    );
    let without_ids = FakeStore {
        team: Some(data(SIMPLE_TEAM)),
        ..FakeStore::default()
    };
    let response = run(
        Some(&without_ids),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    assert!(response.team_info.access_group_details.is_none());
    assert!(response.team_info.access_group_models.is_none());
    assert!(
        !without_ids
            .calls()
            .iter()
            .any(|call| matches!(call, StoreCall::AccessGroups(_)))
    );
}

#[rstest]
#[case::hydrated(
    r#"{"team_id":"t1","members_with_roles":[
        {"user_id":"u2","role":"user"},
        {"user_id":"u1","role":"user"},
        {"user_id":"u2","role":"admin"},
        {"user_email":"roster@example.com","role":"user"},
        {"user_id":"u3","user_email":"kept@example.com","role":"user"},
        {"user_id":"u1","user_email":"","role":"user"}
    ]}"#,
    &[
        ("u1", "one@example.com", "One"),
        ("u2", "two@example.com", "Two"),
        ("u3", "row@example.com", "Three"),
    ][..],
    &[&["u1", "u2", "u3"][..]][..],
    &[
        (Some("u2"), Some("two@example.com"), Some("Two")),
        (Some("u1"), Some("one@example.com"), Some("One")),
        (Some("u2"), Some("two@example.com"), Some("Two")),
        (None, Some("roster@example.com"), None),
        (Some("u3"), Some("kept@example.com"), Some("Three")),
        (Some("u1"), Some("one@example.com"), Some("One")),
    ][..]
)]
#[case::email_only(
    r#"{"team_id":"t1","members_with_roles":[{"user_email":"only@example.com","role":"user"}]}"#,
    &[][..],
    &[][..],
    &[(None, Some("only@example.com"), None)][..]
)]
#[tokio::test]
async fn member_hydration_one_query(
    #[case] team_json: &str,
    #[case] user_fixtures: &[(&str, &str, &str)],
    #[case] expected_calls: &[&[&str]],
    #[case] expected_members: &[(Option<&str>, Option<&str>, Option<&str>)],
) {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let users: Vec<crate::team_info::UserRow> = user_fixtures
        .iter()
        .map(|(user_id, email, alias)| {
            user_row(&format!(
                r#"{{"user_id":"{user_id}","user_email":"{email}","user_alias":"{alias}"}}"#
            ))
        })
        .collect();
    let store = FakeStore {
        team: Some(data(team_json)),
        users,
        ..FakeStore::default()
    };
    let response = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads");
    let actual: Vec<(Option<&str>, Option<&str>, Option<&str>)> = response
        .team_info
        .members_with_roles
        .iter()
        .map(|member| {
            (
                member.user_id.as_deref(),
                member.user_email.as_deref(),
                member.user_alias.as_deref(),
            )
        })
        .collect();
    assert_eq!(actual, expected_members);
    let calls: Vec<Vec<String>> = store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            StoreCall::Users(ids) => Some(ids),
            StoreCall::Team(_)
            | StoreCall::Keys(_, _)
            | StoreCall::Memberships(_)
            | StoreCall::Budget(_)
            | StoreCall::AccessGroups(_) => None,
        })
        .collect();
    let expected_calls: Vec<Vec<String>> = expected_calls
        .iter()
        .map(|ids| ids.iter().map(|id| (*id).to_owned()).collect())
        .collect();
    assert_eq!(calls, expected_calls);
}

#[tokio::test]
async fn model_usage() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let store = FakeStore {
        team: Some(data(
            r#"{"team_id":"t1","model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1d"},"gpt-5":{"max_budget":5,"budget_duration":"1d"}}}"#,
        )),
        ..FakeStore::default()
    };
    let cache = FixedSpends {
        spends: BTreeMap::from([(
            String::from("team_model_spend:t1:gpt-4:1d"),
            CachedSpend::Number(Decimal::new(25, 1)),
        )]),
    };
    let response = run_with_cache(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
        Some(&cache),
    )
    .await
    .expect("the team reads");
    let usage = &response.team_info.model_max_budget_usage;
    assert_eq!(usage.len(), 2);
    let gpt4 = &usage["gpt-4"];
    assert_eq!(gpt4.current_spend, Decimal::new(25, 1));
    assert_eq!(gpt4.budget_limit, Some(Decimal::from(10_i32)));
    assert_eq!(gpt4.time_period, "1d");
    let gpt5 = &usage["gpt-5"];
    assert_eq!(gpt5.current_spend, Decimal::ZERO);
    assert_eq!(gpt5.budget_limit, Some(Decimal::from(5_i32)));
    let unwired = run(
        Some(&store),
        Some("t1"),
        None,
        &caller,
        &team_access,
        &general_settings,
    )
    .await
    .expect("the team reads without a spend cache");
    assert!(unwired.team_info.model_max_budget_usage.is_empty());
}

#[tokio::test]
async fn own_exception_mapping() {
    let cases = vec![
        (
            "no database",
            TeamInfoError::<Infallible>::DatabaseNotConnected,
            500,
            Some(DATABASE_NOT_CONNECTED),
            "auth_error",
            Some("None"),
        ),
        (
            "no team id",
            TeamInfoError::MissingTeamId,
            422,
            Some("Malformed request. No team id passed in."),
            "auth_error",
            Some("None"),
        ),
        (
            "not found",
            TeamInfoError::NotFound {
                team_id: String::from("t1"),
            },
            404,
            Some("Team not found, passed team id: t1."),
            "auth_error",
            Some("None"),
        ),
        (
            "other team key",
            TeamInfoError::Membership(MembershipError::OtherTeamKey {
                key_team: String::from("t2"),
                team: String::from("t1"),
            }),
            403,
            Some("Team key for team=t2 not authorized to access this team=t1"),
            "auth_error",
            Some("None"),
        ),
        (
            "anonymous key",
            TeamInfoError::Membership(MembershipError::AnonymousKey {
                team: String::from("t1"),
            }),
            403,
            Some(
                "API key not authorized to access this team=t1. No user_id or team_id associated with this key.",
            ),
            "auth_error",
            Some("None"),
        ),
        (
            "outsider",
            TeamInfoError::Membership(MembershipError::User {
                user_id: String::from("u9"),
                team: String::from("t1"),
            }),
            403,
            Some("User=u9 not authorized to access this team=t1"),
            "auth_error",
            Some("None"),
        ),
        (
            "denied http exception",
            TeamInfoError::Membership(MembershipError::Access(TeamAccessError::Denied)),
            403,
            Some("You do not have access to this team"),
            "auth_error",
            Some("None"),
        ),
        (
            "denied direct",
            TeamInfoError::Access(TeamAccessError::Denied),
            400,
            Some("Authentication Error, You do not have access to this team"),
            "auth_error",
            Some("None"),
        ),
        (
            "team member permission",
            TeamInfoError::Membership(MembershipError::Access(TeamAccessError::NotTeamMember {
                team_id: String::from("t1"),
                route: String::from("key/info"),
            })),
            401,
            None,
            "team_member_permission_error",
            Some("key/info"),
        ),
        (
            "undecodable row",
            TeamInfoError::Row(TeamInfoRowError::NotAnObject),
            400,
            Some("Authentication Error, the stored team row is not a JSON object"),
            "auth_error",
            Some("None"),
        ),
        (
            "store failure",
            TeamInfoError::Store(support::decode_failure()),
            400,
            Some("Authentication Error, a stored row cannot be decoded"),
            "auth_error",
            Some("None"),
        ),
    ];
    for (name, error, status, message, error_type, param) in cases {
        assert_eq!(error.status(), status, "{name}");
        let proxy_message = error.proxy_message();
        let facts = error.facts();
        assert_eq!(facts.class_name, "ProxyException", "{name}");
        assert_eq!(
            facts.message.as_deref(),
            Some(proxy_message.as_str()),
            "{name}"
        );
        assert_eq!(facts.status_code, Some(status), "{name}");
        assert_eq!(facts.response_status_code, Some(status), "{name}");
        let traceback = error.traceback();
        assert!(
            traceback.starts_with(&error.to_string()),
            "the traceback starts with the mapped error: {name}"
        );
        if name == "store failure" {
            assert!(
                traceback.lines().count() > 1,
                "a source keeps its own traceback line: {name}"
            );
        }
        let exception = error.into_proxy_exception();
        if let Some(message) = message {
            assert_eq!(exception.message, message, "{name}");
        }
        assert_eq!(exception.error_type, error_type, "{name}");
        assert_eq!(exception.param.as_deref(), param, "{name}");
        assert_eq!(exception.code, status.to_string(), "{name}");
    }
}

#[tokio::test]
async fn downstream_proxy_exception() {
    let downstream = ProxyException::new(ProxyExceptionInit {
        message: String::from("Not allowed to call this route"),
        error_type: ProxyErrorTypes::TeamMemberPermissionError.to_string(),
        param: Some(String::from("key/info")),
        code: ExceptionCode::Status(401),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let error: TeamInfoError<Infallible> = TeamInfoError::Proxy(downstream.clone());
    assert_eq!(error.status(), 401);
    assert_eq!(error.proxy_message(), "Not allowed to call this route");
    let facts = error.facts();
    assert_eq!(facts.class_name, "ProxyException");
    assert_eq!(facts.status_code, Some(401));
    assert_eq!(error.into_proxy_exception(), downstream);
}
