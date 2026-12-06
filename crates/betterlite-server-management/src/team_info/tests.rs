#![cfg(test)]

mod errors;
mod postgres;
mod support;

use std::collections::BTreeMap;

use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::team_fields::rows::TeamEditAccess;
use crate::team_info::response::MemberBudgetSource;
use crate::team_info::source::{DATABASE_NOT_CONNECTED, UserRow};

use support::{
    BudgetScenario, Call, FakeStore, FixedSpends, OrgRolesFake, StoreCall, access,
    access_group_detail_ids, auth, budget, budget_lookups, budget_memberships, budget_store,
    budget_table_id, data, groups_fixture, key_read_limits, member_triples, run, run_store,
    serialized_keys, settings, token, user_calls, user_row,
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let error = run(None, Some("t1"), None, call)
        .await
        .expect_err("no database is a 500");
    assert_eq!(error.failure().status, 500);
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    let error = run(Some(&store), None, None, call)
        .await
        .expect_err("no team id is a 422");
    assert_eq!(error.failure().status, 422);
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    store.keys = vec![token(r#"{"token":"k1","team_id":"t1"}"#)];
    let response = run(Some(&store), Some("t1"), Some(3), call)
        .await
        .expect("a positive limit reads the team");
    assert_eq!(response.keys.len(), 1);
    let unlimited = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("an absent limit reads the team");
    assert_eq!(unlimited.keys.len(), 1);
    assert_eq!(key_read_limits(&store, "t1"), [Some(3), None]);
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(None);
    store.team_fails = fails;
    let error = run(Some(&store), Some("t1"), None, call)
        .await
        .expect_err("a missing or failed team read is a 404");
    assert_eq!(error.failure().status, 404);
    assert!(store.calls().contains(&StoreCall::Team("t1".to_owned())));
    let exception = error.into_proxy_exception();
    assert_eq!(exception.message, "Team not found, passed team id: t1.");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "404");
}

#[tokio::test]
async fn undecodable_team_row_is_400() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data("[]")));
    let error = run(Some(&store), Some("t1"), None, call)
        .await
        .expect_err("a stored row that is not a team object is not the missing-row 404");
    assert_eq!(error.failure().status, 400);
    assert_eq!(
        error.failure().message,
        "Authentication Error, the stored team row is not a JSON object"
    );
    assert_eq!(store.calls(), vec![StoreCall::Team(String::from("t1"))]);
}

#[derive(Clone, Copy)]
enum ExpectedAccess {
    Allowed,
    Denied { status: u16, message: &'static str },
}

fn roster_team() -> &'static str {
    r#"{"team_id":"t1","members_with_roles":[{"user_id":"u1","role":"user"}]}"#
}

#[rstest]
#[case::proxy_admin("proxy admin", ADMIN, SIMPLE_TEAM, &[][..], ExpectedAccess::Allowed)]
#[case::proxy_admin_viewer(
    "proxy admin viewer",
    r#"{"user_role":"proxy_admin_viewer","user_id":"viewer"}"#,
    SIMPLE_TEAM,
    &[][..],
    ExpectedAccess::Allowed
)]
#[case::matching_team_key(
    "matching team key",
    r#"{"team_id":"t1"}"#,
    SIMPLE_TEAM,
    &[][..],
    ExpectedAccess::Allowed
)]
#[case::other_team_key(
    "other team key",
    r#"{"team_id":"t2"}"#,
    SIMPLE_TEAM,
    &[][..],
    ExpectedAccess::Denied {
        status: 403,
        message: "Team key for team=t2 not authorized to access this team=t1",
    }
)]
#[case::anonymous_key(
    "anonymous key",
    r#"{"api_key":"sk-anonymous"}"#,
    SIMPLE_TEAM,
    &[][..],
    ExpectedAccess::Denied {
        status: 403,
        message: "API key not authorized to access this team=t1. No user_id or team_id associated with this key.",
    }
)]
#[case::roster_member(
    "roster member",
    r#"{"user_id":"u1"}"#,
    roster_team(),
    &[][..],
    ExpectedAccess::Allowed
)]
#[case::organization_admin(
    "organization admin",
    r#"{"user_id":"u1"}"#,
    TEAM_AND_ORGANIZATION,
    &[("u1", "org1")][..],
    ExpectedAccess::Allowed
)]
#[case::outsider(
    "outsider",
    r#"{"user_id":"u9"}"#,
    roster_team(),
    &[][..],
    ExpectedAccess::Denied {
        status: 403,
        message: "User=u9 not authorized to access this team=t1",
    }
)]
#[tokio::test]
async fn membership_identity_matrix(
    #[case] name: &str,
    #[case] caller_json: &str,
    #[case] team_json: &str,
    #[case] admins: &[(&str, &str)],
    #[case] expected: ExpectedAccess,
) {
    let caller = auth(caller_json);
    let roles = OrgRolesFake::new(admins);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(team_json)));
    let outcome = run(Some(&store), Some("t1"), None, call).await;
    match (outcome, expected) {
        (Ok(_), ExpectedAccess::Allowed) => {}
        (Ok(response), ExpectedAccess::Denied { .. }) => {
            panic!(
                "{name}: expected a denial, got {} keys",
                response.keys.len()
            );
        }
        (Err(error), ExpectedAccess::Allowed) => {
            let failure = error.failure();
            panic!(
                "{name}: expected access, got {} ({})",
                failure.status, failure.message
            );
        }
        (Err(error), ExpectedAccess::Denied { status, message }) => {
            let failure = error.failure();
            assert_eq!(failure.status, status, "{name}");
            assert_eq!(failure.message, message, "{name}");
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(team_json)));
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    let actual: Option<Vec<&str>> = response
        .team_info
        .extra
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(team_json)));
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    assert_eq!(response.team_info.extra.caller_edit_access, expected);
}

#[tokio::test]
async fn key_collection_projection() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    store.keys = vec![
        token(
            r#"{"token":"hashed-a","team_id":"t1","user_id":"u1","budget_id":"b1","key_alias":"first","spend":1.5}"#,
        ),
        token(r#"{"token":"hashed-b","team_id":"t1","expires":"2020-01-01T00:00:00Z","spend":0}"#),
    ];
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    assert_eq!(response.keys.len(), 2);
    let serialized = serialized_keys(&response.keys);
    assert_eq!(serialized[0].token.as_deref(), Some("hashed-a"));
    assert_eq!(serialized[0].user_id.as_deref(), Some("u1"));
    assert_eq!(serialized[0].team_id.as_deref(), Some("t1"));
    assert_eq!(serialized[0].budget_id.as_deref(), Some("b1"));
    assert_eq!(serialized[1].token.as_deref(), Some("hashed-b"));
    assert_eq!(
        store
            .calls()
            .into_iter()
            .filter(|recorded| matches!(recorded, StoreCall::Keys(_, _)))
            .count(),
        1
    );
}

#[rstest]
#[case::found(
    BudgetScenario {
        metadata: r#"{"team_member_budget_id":"b1"}"#,
        fixture_budget: Some("b1"),
        budget_fails: false,
        expected_table: Some("b1"),
        expected_lookups: &["b1"],
        expected_source: MemberBudgetSource::TeamDefault,
    }
)]
#[case::empty_string_found(
    BudgetScenario {
        metadata: r#"{"team_member_budget_id":""}"#,
        fixture_budget: Some(""),
        budget_fails: false,
        expected_table: Some(""),
        expected_lookups: &[""],
        expected_source: MemberBudgetSource::TeamDefault,
    }
)]
#[case::missing(
    BudgetScenario {
        metadata: r#"{"team_member_budget_id":"b1"}"#,
        fixture_budget: None,
        budget_fails: false,
        expected_table: None,
        expected_lookups: &["b1"],
        expected_source: MemberBudgetSource::NoBudget,
    }
)]
#[case::lookup_error(
    BudgetScenario {
        metadata: r#"{"team_member_budget_id":"b1"}"#,
        fixture_budget: Some("b1"),
        budget_fails: true,
        expected_table: None,
        expected_lookups: &["b1"],
        expected_source: MemberBudgetSource::NoBudget,
    }
)]
#[case::non_string(
    BudgetScenario {
        metadata: r#"{"team_member_budget_id":7}"#,
        fixture_budget: None,
        budget_fails: false,
        expected_table: None,
        expected_lookups: &[],
        expected_source: MemberBudgetSource::NoBudget,
    }
)]
#[case::absent(
    BudgetScenario {
        metadata: "{}",
        fixture_budget: None,
        budget_fails: false,
        expected_table: None,
        expected_lookups: &[],
        expected_source: MemberBudgetSource::NoBudget,
    }
)]
#[tokio::test]
async fn default_budget_found_missing_error(#[case] scenario: BudgetScenario) {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = budget_store(&scenario);
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("a failed budget read keeps the team");
    assert_eq!(budget_table_id(&response), scenario.expected_table);
    let expected: Vec<String> = scenario
        .expected_lookups
        .iter()
        .map(|budget_id| String::from(*budget_id))
        .collect();
    assert_eq!(budget_lookups(&store), expected);
    assert_eq!(
        response.team_memberships[0].budget_source,
        scenario.expected_source
    );
}

#[tokio::test]
async fn membership_budget_sources() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","metadata":{"team_member_budget_id":"b1"}}"#,
    )));
    store.memberships = budget_memberships();
    store.budgets = BTreeMap::from([(
        String::from("b1"),
        budget(r#"{"budget_id":"b1","created_at":"2024-01-01T00:00:00Z"}"#),
    )]);
    let response = run(Some(&store), Some("t1"), None, call)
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
}

#[tokio::test]
async fn membership_budget_sources_without_active_default() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","metadata":{"team_member_budget_id":"b1"}}"#,
    )));
    store.memberships = budget_memberships();
    let response = run(Some(&store), Some("t1"), None, call)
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

#[tokio::test]
async fn group_union_and_detail_order() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","access_group_ids":["g2","g1","g2"]}"#,
    )));
    store.groups = groups_fixture();
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    let info = &response.team_info;
    assert_eq!(
        info.extra.access_group_models.as_deref(),
        Some(&[String::from("m1"), String::from("m2"), String::from("m3")][..])
    );
    assert_eq!(
        info.extra.access_group_mcp_server_ids.as_deref(),
        Some(&[String::from("s1"), String::from("s2")][..])
    );
    assert_eq!(
        info.extra.access_group_agent_ids.as_deref(),
        Some(&[String::from("a1"), String::from("a2")][..])
    );
    assert_eq!(access_group_detail_ids(info), ["g2", "g1"]);
}

#[tokio::test]
async fn access_groups_are_read_once() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","access_group_ids":["g2","g1","g2"]}"#,
    )));
    store.groups = groups_fixture();
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    assert_eq!(response.team_info.base.team_id, "t1");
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let mut store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","access_group_ids":["ghost","g1"]}"#,
    )));
    store.groups = groups_fixture();
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    let info = &response.team_info;
    assert_eq!(access_group_detail_ids(info), ["g1"]);
    assert_eq!(
        info.extra.access_group_models.as_deref(),
        Some(&[String::from("m1"), String::from("m2")][..])
    );
}

#[tokio::test]
async fn no_access_group_ids_leave_fields_untouched() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(SIMPLE_TEAM)));
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    assert!(response.team_info.extra.access_group_details.is_none());
    assert!(response.team_info.extra.access_group_models.is_none());
    assert!(
        !store
            .calls()
            .iter()
            .any(|recorded| matches!(recorded, StoreCall::AccessGroups(_)))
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
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let users: Vec<UserRow> = user_fixtures
        .iter()
        .map(|(user_id, email, alias)| {
            user_row(&format!(
                r#"{{"user_id":"{user_id}","user_email":"{email}","user_alias":"{alias}"}}"#
            ))
        })
        .collect();
    let mut store = FakeStore::new(Some(data(team_json)));
    store.users = users;
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads");
    assert_eq!(member_triples(&response.team_info), expected_members);
    let expected: Vec<Vec<String>> = expected_calls
        .iter()
        .map(|ids| ids.iter().map(|id| String::from(*id)).collect())
        .collect();
    assert_eq!(user_calls(&store), expected);
}

#[tokio::test]
async fn model_usage() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1d"},"gpt-5":{"max_budget":5,"budget_duration":"1d"}}}"#,
    )));
    let cache = FixedSpends {
        spends: BTreeMap::from([(
            String::from("team_model_spend:t1:gpt-4:1d"),
            CachedSpend::Number(Decimal::new(25, 1)),
        )]),
    };
    let response = run_store(Some(&store), Some("t1"), None, call, Some(&cache))
        .await
        .expect("the team reads");
    let usage = &response.team_info.extra.model_max_budget_usage;
    assert_eq!(usage.len(), 2);
    let gpt4 = &usage["gpt-4"];
    assert_eq!(gpt4.current_spend, Decimal::new(25, 1));
    assert_eq!(gpt4.budget_limit, Some(Decimal::from(10_i32)));
    assert_eq!(gpt4.time_period, "1d");
    let gpt5 = &usage["gpt-5"];
    assert_eq!(gpt5.current_spend, Decimal::ZERO);
    assert_eq!(gpt5.budget_limit, Some(Decimal::from(5_i32)));
}

#[tokio::test]
async fn model_usage_without_spend_cache_is_empty() {
    let caller = auth(ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let store = FakeStore::new(Some(data(
        r#"{"team_id":"t1","model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1d"}}}"#,
    )));
    let response = run(Some(&store), Some("t1"), None, call)
        .await
        .expect("the team reads without a spend cache");
    assert!(response.team_info.extra.model_max_budget_usage.is_empty());
}
