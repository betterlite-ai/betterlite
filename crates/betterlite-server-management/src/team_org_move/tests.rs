#![cfg(test)]
#![allow(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

mod postgres;
mod support;

use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_cache::keys::{CacheKey, NO_TEAM_MEMBERSHIP};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use chrono::DateTime;
use rust_decimal::Decimal;
use secrecy::ExposeSecret;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::team_delete::audit::team_audit_value;
use crate::team_org_move::audit::TeamUpdateAudit;
use crate::team_org_move::auto_add::auto_add_team_members_to_organization;
use crate::team_org_move::error::TeamOrgMoveError;
use crate::team_org_move::eviction::{AuthMembershipEviction, evict_created_membership_caches};
use crate::team_org_move::fetch::{OrganizationFetch, fetch_and_validate_organization};
use crate::team_org_move::model_table::{ModelAliasWrite, update_model_table};
use crate::team_org_move::validate::{member_user_ids, validate_team_org_change};
use support::{
    ADMIN, EmptyRouter, FakeOrganizations, NOW, RecordingEviction, RecordingMemberAdd,
    RecordingRows, RowEvent, audit_harness, cache_harness, caller, member, organization,
    patch_value, team,
};

fn expected_status(error: &TeamOrgMoveError, status: u16) {
    assert_eq!(
        error.status_code().map(|code| code.as_u16()),
        Some(status),
        "{error}"
    );
}

fn alias_map(entries: &[(&str, &str)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(name, target)| ((*name).to_owned(), JsonData::String((*target).to_owned())))
        .collect()
}

async fn fetch_with(
    organization: Option<OrganizationTableWithMembers>,
    team_row: &LiteLLMTeamTable,
    role: Option<UserRole>,
    add: &RecordingMemberAdd,
) -> (
    Result<OrganizationTableWithMembers, TeamOrgMoveError>,
    FakeOrganizations,
) {
    let organizations = FakeOrganizations::new(organization);
    let router = EmptyRouter::default();
    let port = router.port();
    let fetch = OrganizationFetch {
        organizations: &organizations,
        members: add,
    };
    let result =
        fetch_and_validate_organization("org-1", team_row, role, Some(&port), &fetch).await;
    (result, organizations)
}

async fn scheduled_changed_by(identity: &CallerIdentity, header: Option<&str>) -> Option<String> {
    let harness = audit_harness(true);
    let row = team("team-a").build();
    let patch = patch_value(r#"{"team_alias": "Moved"}"#);
    let entry = TeamUpdateAudit {
        existing_team_row: &row,
        updated_kv: &patch,
        team_id: "team-a",
        litellm_changed_by: header,
        caller: identity,
        litellm_proxy_admin_name: Some(ADMIN),
    };
    harness.schedule(&entry).expect("the audit encodes");
    let records = harness.records().await;
    records
        .first()
        .expect("one inserted record")
        .changed_by
        .clone()
}

#[tokio::test]
async fn move_team_org() {
    let mut org = organization("org-1");
    org.models = vec!["gpt-4"];
    let mut team_row = team("team-a");
    team_row.models = vec!["gpt-4"];
    team_row.members = vec![member(Some("u-new"), None)];
    let add = RecordingMemberAdd::default();
    let row = team_row.build();
    let (result, organizations) =
        fetch_with(Some(org.build()), &row, Some(UserRole::ProxyAdmin), &add).await;
    let moved = result.expect("the move validates");
    assert_eq!(moved.table.organization_id.as_deref(), Some("org-1"));
    assert_eq!(moved.table.models, vec!["gpt-4"]);
    assert_eq!(organizations.calls(), vec!["org-1"]);
    assert_eq!(add.calls(), vec![("org-1".to_owned(), "u-new".to_owned())]);
}

#[test]
fn org_move_denied() {
    let mut org = organization("org-1");
    org.models = vec!["gpt-4"];
    let router = EmptyRouter::default();
    let error =
        validate_team_org_change(&team("team-a").build(), &org.build(), &router.port(), false)
            .expect_err("an empty team model list cannot move into a restricted org");
    assert!(matches!(error, TeamOrgMoveError::AllProxyModelsDenied));
    expected_status(&error, 403);
    assert_eq!(
        error.detail().as_deref(),
        Some(
            "Cannot move team to organization. Team has access to all proxy models, but the organization does not."
        )
    );
}

#[test]
fn target_model_denied() {
    let mut org = organization("org-1");
    org.models = vec!["gpt-4"];
    let mut team_row = team("team-a");
    team_row.models = vec!["gpt-4o"];
    let router = EmptyRouter::default();
    let error = validate_team_org_change(&team_row.build(), &org.build(), &router.port(), false)
        .expect_err("the org cannot access the team model");
    assert!(matches!(error, TeamOrgMoveError::ModelAccess(_)));
    assert_eq!(error.status_code(), None);
    assert_eq!(error.detail(), None);
    let exception = error
        .proxy_exception()
        .expect("the denial carries the proxy exception");
    assert_eq!(exception.code, "403");
    assert_eq!(exception.param.as_deref(), Some("model"));
}

#[tokio::test]
async fn auto_add_org_members() {
    let mut org = organization("org-1");
    org.members = vec!["u1".to_owned()];
    let mut team_row = team("team-a");
    team_row.members = vec![
        member(Some("u1"), None),
        member(Some("u2"), None),
        member(Some("u3"), None),
    ];
    let add = RecordingMemberAdd::default();
    let row = team_row.build();
    let (result, _) = fetch_with(Some(org.build()), &row, Some(UserRole::ProxyAdmin), &add).await;
    result.expect("the move validates");
    assert_eq!(
        add.calls(),
        vec![
            ("org-1".to_owned(), "u2".to_owned()),
            ("org-1".to_owned(), "u3".to_owned()),
        ]
    );
}

#[tokio::test]
async fn model_alias_row_update() {
    let rows = RecordingRows::default();
    let aliases = alias_map(&[("gpt-4", "gpt-4-turbo")]);
    let stored = update_model_table(Some(&aliases), Some(41), Some("caller-user"), ADMIN, &rows)
        .await
        .expect("the upsert runs")
        .expect("the row id");
    assert_eq!(stored, 7);
    let expected = ModelAliasWrite {
        aliases: r#"{"gpt-4":"gpt-4-turbo"}"#.to_owned(),
        created_by: "caller-user".to_owned(),
        updated_by: "caller-user".to_owned(),
    };
    assert_eq!(rows.events(), vec![RowEvent::Upsert(41, expected)]);
}

#[tokio::test]
async fn new_membership_invalidation() {
    let eviction = RecordingEviction::default();
    let user_ids = vec!["u1".to_owned(), "u2".to_owned()];
    evict_created_membership_caches(&user_ids, "team-a", &eviction)
        .await
        .expect("the invalidations run");
    assert_eq!(
        eviction.calls(),
        vec!["u1:team-a".to_owned(), "u2:team-a".to_owned()]
    );
    let empty = RecordingEviction::default();
    evict_created_membership_caches(&[], "team-a", &empty)
        .await
        .expect("an empty roster evicts nothing");
    assert!(empty.calls().is_empty());
}

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::failure_effects().await;
}

#[tokio::test]
async fn router_missing_500() {
    let organizations = FakeOrganizations::new(None);
    let add = RecordingMemberAdd::default();
    let fetch = OrganizationFetch {
        organizations: &organizations,
        members: &add,
    };
    let error = fetch_and_validate_organization(
        "org-1",
        &team("team-a").build(),
        Some(UserRole::ProxyAdmin),
        None,
        &fetch,
    )
    .await
    .expect_err("without a router the move stops");
    assert!(matches!(error, TeamOrgMoveError::NoLlmRouter));
    expected_status(&error, 500);
    assert_eq!(
        error.detail().as_deref(),
        Some("No models configured on proxy")
    );
    assert!(organizations.calls().is_empty());
    assert!(add.calls().is_empty());
}

#[tokio::test]
async fn org_missing_404() {
    let add = RecordingMemberAdd::default();
    let (result, organizations) = fetch_with(None, &team("team-a").build(), None, &add).await;
    let error = result.expect_err("a missing organization stops the move");
    assert!(matches!(error, TeamOrgMoveError::OrganizationNotFound(_)));
    expected_status(&error, 404);
    assert_eq!(
        error.detail().as_deref(),
        Some("Organization not found, passed organization_id=org-1")
    );
    assert_eq!(organizations.calls(), vec!["org-1"]);
    assert!(add.calls().is_empty());
}

#[tokio::test]
async fn expanded_org_read() {
    let mut org = organization("org-1");
    org.models = vec!["gpt-4"];
    org.max_budget = Some(Decimal::from(100_i64));
    org.members = vec!["u1".to_owned()];
    org.teams = vec![team("team-child").build()];
    let mut team_row = team("team-a");
    team_row.models = vec!["gpt-4"];
    team_row.members = vec![member(Some("u1"), None)];
    let add = RecordingMemberAdd::default();
    let row = team_row.build();
    let (result, organizations) =
        fetch_with(Some(org.build()), &row, Some(UserRole::ProxyAdmin), &add).await;
    let found = result.expect("the move validates");
    assert_eq!(found.members.len(), 1);
    assert_eq!(found.members[0].user_id, "u1");
    assert_eq!(found.teams.len(), 1);
    assert_eq!(found.teams[0].fields.base.team_id, "team-child");
    assert_eq!(
        found
            .table
            .litellm_budget_table
            .as_ref()
            .and_then(|budget| budget.max_budget),
        Some(Decimal::from(100_i64))
    );
    assert_eq!(organizations.calls(), vec!["org-1"]);
    assert!(add.calls().is_empty());
}

#[test]
fn same_org_no_checks() {
    let mut org = organization("org-1");
    org.models = vec!["gpt-4"];
    org.max_budget = Some(Decimal::from(10_i64));
    let mut team_row = team("team-a");
    team_row.organization_id = Some("org-1");
    team_row.max_budget = Some(Decimal::from(50_i64));
    team_row.members = vec![member(Some("stranger"), None)];
    let router = EmptyRouter::default();
    assert!(
        validate_team_org_change(&team_row.build(), &org.build(), &router.port(), false)
            .expect("an unchanged organization skips every check")
    );
}

#[test]
fn org_all_models() {
    let mut org = organization("org-1");
    org.models = vec!["all-proxy-models"];
    let router = EmptyRouter::default();
    assert!(
        validate_team_org_change(&team("team-a").build(), &org.build(), &router.port(), false)
            .expect("the org may use every proxy model")
    );
}

#[tokio::test]
async fn empty_team_models_denied() {
    let mut org = organization("org-1");
    org.models = vec!["gpt-4"];
    let add = RecordingMemberAdd::default();
    let (result, _) = fetch_with(Some(org.build()), &team("team-a").build(), None, &add).await;
    let error = result.expect_err("an empty team model list is denied");
    assert!(matches!(error, TeamOrgMoveError::AllProxyModelsDenied));
    expected_status(&error, 403);
    assert!(add.calls().is_empty());
}

#[test]
fn max_budget_zero_cap() {
    let mut org = organization("org-1");
    org.max_budget = Some(Decimal::ZERO);
    let mut team_row = team("team-a");
    team_row.max_budget = Some(Decimal::from(10_i64));
    let router = EmptyRouter::default();
    let error = validate_team_org_change(&team_row.build(), &org.build(), &router.port(), false)
        .expect_err("a zero org budget is a real cap");
    assert!(matches!(error, TeamOrgMoveError::MaxBudgetExceeded { .. }));
    expected_status(&error, 403);
    let mut zero_team = team("team-a");
    zero_team.max_budget = Some(Decimal::ZERO);
    assert!(
        validate_team_org_change(&zero_team.build(), &org.build(), &router.port(), false)
            .expect("an equal zero budget fits the cap")
    );
}

#[test]
fn null_budget_skipped() {
    let mut org = organization("org-1");
    org.max_budget = Some(Decimal::ZERO);
    let router = EmptyRouter::default();
    assert!(
        validate_team_org_change(&team("team-a").build(), &org.build(), &router.port(), false)
            .expect("a null team budget skips the comparison")
    );
    let mut funded = team("team-a");
    funded.max_budget = Some(Decimal::from(50_i64));
    let uncapped = organization("org-1");
    assert!(
        validate_team_org_change(&funded.build(), &uncapped.build(), &router.port(), false)
            .expect("an organization without a budget table has no cap")
    );
    let mut budget_without_max = organization("org-1");
    budget_without_max.tpm_limit = Some(10);
    assert!(
        validate_team_org_change(
            &funded.build(),
            &budget_without_max.build(),
            &router.port(),
            false
        )
        .expect("an organization budget without a max_budget has no cap")
    );
}

#[test]
fn zero_rate_ceiling_skipped() {
    let mut org = organization("org-1");
    org.tpm_limit = Some(0);
    org.rpm_limit = Some(0);
    let mut team_row = team("team-a");
    team_row.tpm_limit = Some(5);
    team_row.rpm_limit = Some(5);
    let router = EmptyRouter::default();
    assert!(
        validate_team_org_change(&team_row.build(), &org.build(), &router.port(), false)
            .expect("a zero org ceiling is falsy and skips the rate checks")
    );
    let mut budgeted = organization("org-1");
    budgeted.max_budget = Some(Decimal::from(100_i64));
    assert!(
        validate_team_org_change(&team_row.build(), &budgeted.build(), &router.port(), false)
            .expect("an organization without rate ceilings skips the rate checks")
    );
}

#[test]
fn limit_check_order() {
    let mut org = organization("org-1");
    org.max_budget = Some(Decimal::from(10_i64));
    org.tpm_limit = Some(10);
    org.rpm_limit = Some(10);
    org.members = vec!["u1".to_owned()];
    let router = EmptyRouter::default();
    let mut over_budget = team("team-a");
    over_budget.max_budget = Some(Decimal::from(50_i64));
    over_budget.tpm_limit = Some(100);
    over_budget.rpm_limit = Some(100);
    over_budget.members = vec![member(Some("stranger"), None)];
    let budget_denial =
        validate_team_org_change(&over_budget.build(), &org.build(), &router.port(), false)
            .expect_err("the budget is checked before membership and rates");
    assert!(matches!(
        budget_denial,
        TeamOrgMoveError::MaxBudgetExceeded { .. }
    ));
    let mut missing_member = team("team-a");
    missing_member.tpm_limit = Some(100);
    missing_member.rpm_limit = Some(100);
    missing_member.members = vec![member(Some("stranger"), None)];
    let roster_denial =
        validate_team_org_change(&missing_member.build(), &org.build(), &router.port(), false)
            .expect_err("membership is checked before the rate ceilings");
    assert!(matches!(
        roster_denial,
        TeamOrgMoveError::MembersNotInOrganization(_)
    ));
    let mut over_tpm = missing_member;
    over_tpm.members = vec![member(Some("u1"), None)];
    let token_denial =
        validate_team_org_change(&over_tpm.build(), &org.build(), &router.port(), false)
            .expect_err("tpm is checked before rpm");
    assert!(matches!(
        token_denial,
        TeamOrgMoveError::TpmLimitExceeded { .. }
    ));
    let mut excess_requests = over_tpm;
    excess_requests.tpm_limit = Some(5);
    let request_denial = validate_team_org_change(
        &excess_requests.build(),
        &org.build(),
        &router.port(),
        false,
    )
    .expect_err("the over-limit rpm is reported last");
    assert!(matches!(
        request_denial,
        TeamOrgMoveError::RpmLimitExceeded { .. }
    ));
    let mut equal_rates = team("team-a");
    equal_rates.tpm_limit = Some(10);
    equal_rates.rpm_limit = Some(10);
    assert!(
        validate_team_org_change(&equal_rates.build(), &org.build(), &router.port(), false)
            .expect("a rate ceiling equal to the organization's fits")
    );
}

#[test]
fn proxy_bypasses_members_only() {
    let org = organization("org-1");
    let router = EmptyRouter::default();
    let mut team_row = team("team-a");
    team_row.members = vec![member(Some("stranger"), None)];
    assert!(
        validate_team_org_change(&team_row.build(), &org.build(), &router.port(), true)
            .expect("a proxy admin bypasses the membership check")
    );
    let mut over_budget = team_row;
    over_budget.max_budget = Some(Decimal::from(50_i64));
    let mut capped = organization("org-1");
    capped.max_budget = Some(Decimal::from(10_i64));
    let error =
        validate_team_org_change(&over_budget.build(), &capped.build(), &router.port(), true)
            .expect_err("a proxy admin still honors the budget");
    assert!(matches!(error, TeamOrgMoveError::MaxBudgetExceeded { .. }));
}

#[test]
fn null_member_rejected() {
    let org = organization("org-1");
    let router = EmptyRouter::default();
    let mut team_row = team("team-a");
    team_row.members = vec![member(None, Some("email-only@example.com"))];
    let error = validate_team_org_change(&team_row.build(), &org.build(), &router.port(), false)
        .expect_err("an email-only member has no user_id in the organization");
    let TeamOrgMoveError::MembersNotInOrganization(missing) = error else {
        panic!("the membership denial is reported");
    };
    assert_eq!(missing, vec![None::<String>]);
}

#[test]
fn default_user_exempt() {
    let mut org = organization("org-1");
    org.members = vec!["u1".to_owned()];
    let router = EmptyRouter::default();
    let mut team_row = team("team-a");
    team_row.members = vec![member(Some("u1"), None), member(Some(ADMIN), None)];
    assert!(
        validate_team_org_change(&team_row.build(), &org.build(), &router.port(), false)
            .expect("the literal default_user_id is exempt from membership")
    );
}

#[tokio::test]
async fn no_caller_nonadmin() {
    let mut org = organization("org-1");
    org.members = vec!["u1".to_owned()];
    let mut team_row = team("team-a");
    team_row.members = vec![member(Some("u2"), None)];
    let add = RecordingMemberAdd::default();
    let row = team_row.build();
    let (result, organizations) = fetch_with(Some(org.build()), &row, None, &add).await;
    let error = result.expect_err("a missing caller is not a proxy admin");
    assert!(matches!(
        error,
        TeamOrgMoveError::MembersNotInOrganization(_)
    ));
    assert_eq!(organizations.calls(), vec!["org-1"]);
    assert!(add.calls().is_empty());
}

#[tokio::test]
async fn auto_add_skip_matrix() {
    let mut org = organization("org-1");
    org.members = vec!["u-existing".to_owned(), "u-admin".to_owned()];
    let mut team_row = team("team-a");
    team_row.members = vec![
        member(Some("u-existing"), None),
        member(Some(ADMIN), None),
        member(None, Some("email-only@example.com")),
        member(Some("u-admin"), None),
        member(Some("u-new"), None),
    ];
    let add = RecordingMemberAdd::default();
    let row = team_row.build();
    let (result, _) = fetch_with(Some(org.build()), &row, Some(UserRole::ProxyAdmin), &add).await;
    result.expect("the move validates");
    assert_eq!(add.calls(), vec![("org-1".to_owned(), "u-new".to_owned())]);
    let mut nameless = organization("org-1").build();
    nameless.table.organization_id = None;
    let mut mover = team("team-a");
    mover.members = vec![member(Some("u-new"), None)];
    let unaddressable = RecordingMemberAdd::default();
    auto_add_team_members_to_organization(&mover.build(), &nameless, &unaddressable).await;
    assert!(unaddressable.calls().is_empty());
}

#[tokio::test]
async fn duplicate_auto_add() {
    let org = organization("org-1");
    let mut team_row = team("team-a");
    team_row.members = vec![member(Some("u-new"), None), member(Some("u-new"), None)];
    let add = RecordingMemberAdd::default();
    let row = team_row.build();
    let (result, _) = fetch_with(Some(org.build()), &row, Some(UserRole::ProxyAdmin), &add).await;
    result.expect("the move validates");
    assert_eq!(
        add.calls(),
        vec![
            ("org-1".to_owned(), "u-new".to_owned()),
            ("org-1".to_owned(), "u-new".to_owned()),
        ]
    );
}

#[tokio::test]
async fn auto_add_failure_continues() {
    let org = organization("org-1");
    let mut team_row = team("team-a");
    team_row.members = vec![member(Some("u-bad"), None), member(Some("u-good"), None)];
    let add = RecordingMemberAdd {
        calls: Mutex::new(Vec::new()),
        fail_for: vec!["u-bad".to_owned()],
    };
    let row = team_row.build();
    let (result, _) = fetch_with(Some(org.build()), &row, Some(UserRole::ProxyAdmin), &add).await;
    let found = result.expect("a failed auto-add does not reject the move");
    assert_eq!(found.table.organization_id.as_deref(), Some("org-1"));
    assert_eq!(
        add.calls(),
        vec![
            ("org-1".to_owned(), "u-bad".to_owned()),
            ("org-1".to_owned(), "u-good".to_owned()),
        ]
    );
}

#[tokio::test]
async fn alias_empty_dict() {
    let rows = RecordingRows::default();
    let empty = BTreeMap::new();
    let stored = update_model_table(Some(&empty), None, Some("caller-user"), ADMIN, &rows)
        .await
        .expect("an empty alias map still writes")
        .expect("the created row id");
    assert_eq!(stored, 7);
    let expected = ModelAliasWrite {
        aliases: "{}".to_owned(),
        created_by: "caller-user".to_owned(),
        updated_by: "caller-user".to_owned(),
    };
    assert_eq!(rows.events(), vec![RowEvent::Create(expected)]);
}

#[tokio::test]
async fn alias_noop() {
    let rows = RecordingRows::default();
    let stored = update_model_table(None, Some(5), Some("caller-user"), ADMIN, &rows)
        .await
        .expect("a null alias map returns the input id");
    assert_eq!(stored, Some(5));
    assert!(rows.events().is_empty());
}

#[tokio::test]
async fn alias_create_upsert_actor() {
    let rows = RecordingRows::default();
    let aliases = alias_map(&[("gpt-4", "gpt-4-turbo")]);
    let created = update_model_table(Some(&aliases), None, Some("caller-user"), ADMIN, &rows)
        .await
        .expect("the create runs");
    assert_eq!(created, Some(7));
    let created_write = ModelAliasWrite {
        aliases: r#"{"gpt-4":"gpt-4-turbo"}"#.to_owned(),
        created_by: "caller-user".to_owned(),
        updated_by: "caller-user".to_owned(),
    };
    let upserted = update_model_table(Some(&aliases), Some(7), None, ADMIN, &rows)
        .await
        .expect("the upsert runs");
    assert_eq!(upserted, Some(7));
    let upsert_write = ModelAliasWrite {
        aliases: created_write.aliases.clone(),
        created_by: ADMIN.to_owned(),
        updated_by: ADMIN.to_owned(),
    };
    assert_eq!(
        rows.events(),
        vec![
            RowEvent::Create(created_write),
            RowEvent::Upsert(7, upsert_write),
        ]
    );
}

#[tokio::test]
async fn audit_before_double_json() {
    let mut team_row = team("team-a");
    team_row.members = vec![member(Some("u1"), Some("u1@example.com"))];
    let row = team_row.build();
    let projected = team_audit_value(&row).expect("the before image encodes");
    let before = serde_json::to_string(&JsonValue::String(projected))
        .expect("the before image encodes a second time");
    let outer: JsonValue = serde_json::from_str(&before).expect("the before image is JSON");
    let JsonValue::String(inner) = outer else {
        panic!("existing_team_row.json is encoded a second time");
    };
    let image: JsonValue = serde_json::from_str(&inner).expect("the inner image is JSON");
    assert_eq!(image["team_id"], "team-a");
    let harness = audit_harness(true);
    let patch = patch_value(r#"{"team_alias": "Moved"}"#);
    let identity = caller(Some("caller-user"), None);
    let entry = TeamUpdateAudit {
        existing_team_row: &row,
        updated_kv: &patch,
        team_id: "team-a",
        litellm_changed_by: None,
        caller: &identity,
        litellm_proxy_admin_name: Some(ADMIN),
    };
    harness.schedule(&entry).expect("the audit encodes");
    assert_eq!(harness.spawner.kept(), 1);
    let records = harness.records().await;
    let record = records.first().expect("one inserted record");
    assert_eq!(record.action, AuditAction::Updated);
    assert_eq!(record.table_name, AuditTable::Team);
    assert_eq!(record.object_id, "team-a");
    assert_eq!(record.id, "test-audit-id");
    assert_eq!(record.changed_by.as_deref(), Some("caller-user"));
    assert_eq!(
        record.updated_at,
        DateTime::parse_from_rfc3339(NOW).expect("the harness timestamp")
    );
    assert_eq!(
        record
            .changed_by_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-test-key")
    );
    assert_eq!(record.before_value, Some(image));
    assert_eq!(record.updated_values, Some(patch));
}

#[tokio::test]
async fn audit_changed_by() {
    let identity = caller(Some("caller-user"), None);
    assert_eq!(
        scheduled_changed_by(&identity, Some("header-user"))
            .await
            .as_deref(),
        Some("caller-user")
    );
    let allowed = caller(
        Some("caller-user"),
        Some(patch_value(r#"{"allow_litellm_changed_by_header": true}"#)),
    );
    assert_eq!(
        scheduled_changed_by(&allowed, Some("header-user"))
            .await
            .as_deref(),
        Some("header-user")
    );
    let anonymous = caller(None, None);
    assert_eq!(
        scheduled_changed_by(&anonymous, None).await.as_deref(),
        Some(ADMIN)
    );
}

#[test]
fn string_member_ids() {
    let members = vec![
        member(Some(""), None),
        member(None, Some("email-only@example.com")),
        member(Some("u1"), None),
        member(Some("u1"), None),
    ];
    assert_eq!(member_user_ids(&members), vec!["", "u1", "u1"]);
}

#[tokio::test]
async fn parallel_eviction_error() {
    let eviction = RecordingEviction {
        calls: Mutex::new(Vec::new()),
        fail_for: vec!["u-bad".to_owned()],
        slow_for: vec!["u-slow".to_owned()],
    };
    let user_ids = vec!["u-bad".to_owned(), "u-slow".to_owned()];
    let error = evict_created_membership_caches(&user_ids, "team-a", &eviction)
        .await
        .expect_err("the first failure is raised");
    assert!(matches!(error, InvalidationError::SpendOutOfRange(_)));
    assert_eq!(
        eviction.calls(),
        vec!["u-bad:team-a".to_owned(), "u-slow:team-a".to_owned()]
    );
}

#[tokio::test]
async fn negative_cache_evicted() {
    let harness = cache_harness();
    let auth_key = CacheKey::TeamMembershipAuth {
        team_id: "team-a",
        user_id: "u1",
    }
    .render();
    let reservation_key = CacheKey::TeamMembershipReservation {
        user_id: "u1",
        team_id: "team-a",
    }
    .render();
    let other_key = CacheKey::TeamMembershipAuth {
        team_id: "team-a",
        user_id: "u2",
    }
    .render();
    let options = WriteOptions {
        ttl: None,
        local_only: true,
        refresh_ttl: false,
    };
    let sentinel = Json::Text(NO_TEAM_MEMBERSHIP.to_owned());
    harness
        .cache
        .async_set(Some(auth_key.as_str()), &sentinel, options)
        .await
        .expect("the negative entry seeds");
    harness
        .cache
        .async_set(Some(reservation_key.as_str()), &sentinel, options)
        .await
        .expect("the reservation seeds");
    harness
        .cache
        .async_set(Some(other_key.as_str()), &Json::Bool(true), options)
        .await
        .expect("the other membership seeds");
    harness
        .cache
        .async_set(Some("keep"), &Json::Bool(true), options)
        .await
        .expect("the bystander seeds");
    assert!(harness.cache.get(&auth_key, true).is_some());
    let inflight = MembershipInflight::<()>::default();
    let eviction = AuthMembershipEviction {
        invalidation: &harness.invalidation,
        inflight: &inflight,
    };
    evict_created_membership_caches(&["u1".to_owned()], "team-a", &eviction)
        .await
        .expect("the invalidation runs");
    assert_eq!(harness.cache.get(&auth_key, true), None);
    assert_eq!(harness.cache.get(&reservation_key, true), None);
    assert!(harness.cache.get(&other_key, true).is_some());
    assert!(harness.cache.get("keep", true).is_some());
}
