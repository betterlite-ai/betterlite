#![allow(
    clippy::too_many_lines,
    reason = "the absent-column defaults read as one list of assertions"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::team_create::{Settings as LegacyDefaults, TeamDefaultSettings};
use betterlite_config::sections::team_fields::ValidationTimeout;
use betterlite_config::sections::team_limits::DefaultTeamParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::team_fields::metadata::TeamMetadataValidationPayload;
use crate::team_fields::python_validator::ValidatorFailure;
use crate::team_fields::validation::{TeamMetadataValidator, TeamMetadataValidatorRegistry};
use crate::team_request_contracts::create::NewTeamRequest;

use super::super::error::TeamCreateError;
use super::super::preflight;
use super::support::{
    Environment, FakeBackend, admin, json, ordinary, organization, principal, request, user_row,
};

fn detail_text(error: &TeamCreateError) -> String {
    error.to_string()
}

fn http_failure(error: &TeamCreateError) -> (u16, String) {
    let TeamCreateError::Http { status, message } = error else {
        panic!("expected an HTTPException, got {error:?}");
    };
    (*status, message.clone())
}

fn standard() -> Environment {
    Environment::new(FakeBackend::default().with_database())
}

fn duration_default(duration: Option<&str>, max_budget: Option<Decimal>) -> DefaultTeamParams {
    DefaultTeamParams {
        models: None,
        max_budget,
        budget_duration: duration.map(str::to_owned),
        tpm_limit: None,
        rpm_limit: None,
        team_member_permissions: None,
        organization_id: None,
    }
}

fn organization_json() -> OrganizationTable {
    organization(
        r#"{"organization_id":"org-1","budget_id":"org-budget","created_by":"admin","updated_by":"admin"}"#,
    )
}

#[tokio::test]
async fn no_database() {
    let environment = Environment::new(FakeBackend::default());
    let team = request(r#"{"team_alias":"no-db"}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    assert!(matches!(error, TeamCreateError::NoDatabase));
    assert_eq!(error.status(), 500);
    assert_eq!(detail_text(&error), "No db connected");
}

enum RefusedBudget {
    Negative(&'static str),
    NonFinite(GuardAmount, &'static str),
}

#[rstest]
#[case::max_budget(RefusedBudget::Negative("max_budget"))]
#[case::team_member_budget(RefusedBudget::Negative("team_member_budget"))]
#[case::soft_budget(RefusedBudget::Negative("soft_budget"))]
#[case::nan(RefusedBudget::NonFinite(GuardAmount::Nan, "nan"))]
#[case::positive_infinity(RefusedBudget::NonFinite(GuardAmount::PositiveInfinity, "inf"))]
#[case::negative_infinity(RefusedBudget::NonFinite(GuardAmount::NegativeInfinity, "-inf"))]
#[tokio::test]
async fn each_negative_or_nonfinite_budget(#[case] case: RefusedBudget) {
    match case {
        RefusedBudget::Negative(field) => {
            let environment = standard();
            let body = format!(r#"{{"{field}":-1}}"#);
            let team = request(&body);
            let error = environment
                .run(&team, &admin(), &principal(true), &super::support::cipher())
                .await
                .unwrap_err();
            let (status, detail) = http_failure(&error);
            assert_eq!(status, 400, "{field} is refused");
            assert!(
                detail.contains(&format!(
                    "{field} must be a non-negative finite number. Received: -1.0"
                )),
                "{field}: {detail}"
            );
        }
        RefusedBudget::NonFinite(amount, received) => {
            let error = preflight::validate_budget_amount("max_budget", Some(amount)).unwrap_err();
            let (status, detail) = http_failure(&error);
            assert_eq!(status, 400);
            assert!(
                detail.contains(&format!(
                    "max_budget must be a non-negative finite number. Received: {received}"
                )),
                "{detail}"
            );
        }
    }
}

#[tokio::test]
async fn zero_budget() {
    let environment = standard();
    let team = request(r#"{"max_budget":0,"team_member_budget":0}"#);
    let created = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("zero budgets are allowed");
    assert!(!created.fields.base.team_id.is_empty());
}

#[rstest]
#[case::equal("10", "10")]
#[case::above("11", "10")]
#[tokio::test]
async fn soft_budget_equal_or_above(#[case] soft: &str, #[case] maximum: &str) {
    let environment = standard();
    let team = request(&format!(
        r#"{{"max_budget":{maximum},"soft_budget":{soft}}}"#
    ));
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(
        detail.contains("must be strictly lower than max_budget"),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("soft_budget ({soft}.0)")),
        "{detail}"
    );
    assert!(
        detail.contains(&format!("max_budget ({maximum}.0)")),
        "{detail}"
    );
}

#[tokio::test]
async fn soft_budget_without_explicit_max() {
    let mut environment = standard();
    environment.team_limits.default_team_params =
        Some(duration_default(None, Some(Decimal::from(5_i32))));
    let team = request(r#"{"soft_budget":10}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("the comparison runs before the configured max_budget default");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("max_budget"),
        Some(&JsonData::Number(serde_json::Number::from(5_i32)))
    );
}

#[tokio::test]
async fn explicit_null_budget_duration_suppresses_default() {
    let mut environment = standard();
    environment.team_limits.default_team_params = Some(duration_default(Some("30d"), None));
    let team = request(r#"{"budget_duration":null}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with a never-resetting budget");
    let inserted = environment.backend.inserted_team();
    assert_eq!(inserted.get("budget_duration"), None);
    assert_eq!(inserted.get("budget_reset_at"), None);
}

#[tokio::test]
async fn omitted_budget_duration_takes_default() {
    let mut environment = standard();
    environment.team_limits.default_team_params = Some(duration_default(Some("30d"), None));
    let team = request(r#"{"team_alias":"defaulted"}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with the configured budget duration");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("budget_duration"),
        Some(&JsonData::String(String::from("30d")))
    );
}

#[rstest]
#[case::team_budget_duration(r#"{"budget_duration":"nonsense"}"#)]
#[case::member_budget_duration(r#"{"team_member_budget_duration":"nonsense"}"#)]
#[tokio::test]
async fn invalid_durations(#[case] body: &str) {
    let environment = standard();
    let team = request(body);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, _) = http_failure(&error);
    assert_eq!(status, 400, "{body}");
}

#[tokio::test]
async fn model_budget_guard() {
    let environment = standard();
    let team = request(r#"{"model_max_budget":{"gpt-4":{"max_budget":10}}}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(detail.contains("requires a budget_duration"), "{detail}");
}

#[tokio::test]
async fn output_estimates_admin_only() {
    let environment = standard();
    let team = request(r#"{"default_estimated_output_tokens":100}"#);
    let error = environment
        .run(
            &team,
            &ordinary("creator"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .unwrap_err();
    let (status, _) = http_failure(&error);
    assert_eq!(status, 403);
}

#[tokio::test]
async fn batch_limit_admin_only() {
    let environment = standard();
    let team = request(r#"{"metadata":{"batch_enqueued_token_limit":100}}"#);
    let error = environment
        .run(
            &team,
            &ordinary("creator"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .unwrap_err();
    let (status, _) = http_failure(&error);
    assert_eq!(status, 403);
}

#[tokio::test]
async fn generated_team_id() {
    let environment = standard();
    let team = request(r#"{"team_alias":"generated"}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team without an id");
    let inserted = environment.backend.inserted_team();
    let Some(JsonData::String(team_id)) = inserted.get("team_id") else {
        panic!("the row carries a generated team id");
    };
    let parsed = uuid::Uuid::parse_str(team_id).expect("a generated uuid");
    assert_eq!(parsed.to_string(), *team_id);
}

#[tokio::test]
async fn reserved_team_id() {
    let environment = standard();
    let team = request(r#"{"team_id":"litellm-dashboard"}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(
        detail.contains("reserved for LiteLLM UI dashboard sessions"),
        "{detail}"
    );
}

#[tokio::test]
async fn duplicate_team_id() {
    let mut environment = standard();
    environment.backend.existing_team = Some(String::from("taken"));
    let team = request(r#"{"team_id":"taken"}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(
        detail.contains("Team id = taken already exists. Please use a different team id."),
        "{detail}"
    );
}

#[tokio::test]
async fn duplicate_alias_allowed() {
    let environment = standard();
    let first = request(r#"{"team_alias":"shared-alias"}"#);
    environment
        .run(
            &first,
            &admin(),
            &principal(true),
            &super::support::cipher(),
        )
        .await
        .expect("no duplicate alias guard");
    let second = request(r#"{"team_alias":"shared-alias"}"#);
    environment
        .run(
            &second,
            &admin(),
            &principal(true),
            &super::support::cipher(),
        )
        .await
        .expect("no duplicate alias guard");
    assert_eq!(
        environment.backend.inserted_team().get("team_alias"),
        Some(&JsonData::String(String::from("shared-alias")))
    );
}

#[tokio::test]
async fn missing_organization() {
    let environment = standard();
    let team = request(r#"{"organization_id":"org-missing"}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        "Organization not found for organization_id=org-missing"
    );
}

#[tokio::test]
async fn org_ceiling() {
    let mut environment = standard();
    environment.backend.organization = Some(organization_json());
    environment.backend.org_rejection = Some(String::from("Organization budget ceiling reached"));
    let team = request(r#"{"organization_id":"org-1","max_budget":50}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(
        detail.contains("Organization budget ceiling reached"),
        "{detail}"
    );
    assert_eq!(*environment.backend.org_checks.lock().unwrap(), 1);
}

#[tokio::test]
async fn standalone_user_ceiling() {
    let mut environment = standard();
    environment.cache = Arc::new(super::support::RecordingCache::with_user(Some(user_row(
        Some(Decimal::from(10_i32)),
    ))));
    let team = request(r#"{"max_budget":20}"#);
    let error = environment
        .run(
            &team,
            &ordinary("caller"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(detail.contains("higher than user max"), "{detail}");
    assert!(detail.contains("User max budget=10"), "{detail}");
    assert_eq!(environment.cache.read_count(), 1);
}

#[tokio::test]
async fn org_skips_user_ceiling() {
    let mut environment = standard();
    environment.backend.organization = Some(organization_json());
    environment.cache = Arc::new(super::support::RecordingCache::with_user(Some(user_row(
        Some(Decimal::from(10_i32)),
    ))));
    let team = request(r#"{"organization_id":"org-1","max_budget":20}"#);
    environment
        .run(
            &team,
            &ordinary("caller"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .expect("an organization team skips the user ceiling");
    assert_eq!(environment.cache.read_count(), 0);
}

#[tokio::test]
async fn creator_membership() {
    let environment = standard();
    let team = request(r#"{"team_alias":"with-creator"}"#);
    environment
        .run(
            &team,
            &ordinary("creator"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .expect("a standalone team");
    let roster = environment.backend.added_roster();
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].base.user_id.as_deref(), Some("creator"));
    assert_eq!(roster[0].role, MemberRole::Admin);
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("members_with_roles"),
        Some(&JsonData::Array(Vec::new()))
    );
}

#[tokio::test]
async fn creator_already_present() {
    let environment = standard();
    let team = request(
        r#"{"members_with_roles":[{"user_id":"creator","role":"user"}],"team_alias":"with-creator"}"#,
    );
    environment
        .run(
            &team,
            &ordinary("creator"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .expect("a standalone team");
    let roster = environment.backend.added_roster();
    assert_eq!(roster.len(), 1);
    assert_eq!(roster[0].base.user_id.as_deref(), Some("creator"));
    assert_eq!(roster[0].role, MemberRole::User);
}

#[tokio::test]
async fn creator_without_user_id() {
    let environment = standard();
    let no_id = super::support::caller(r#"{"user_role":"internal_user"}"#);
    let team = request(r#"{"team_alias":"anonymous-creator"}"#);
    environment
        .run(&team, &no_id, &principal(false), &super::support::cipher())
        .await
        .expect("a standalone team");
    assert!(environment.backend.added_roster().is_empty());
}

#[rstest]
#[case::passthrough_routes(r#"{"allowed_passthrough_routes":["/v1/chat/completions"]}"#)]
#[case::guardrail_opt_out(r#"{"disable_global_guardrails":true}"#)]
#[tokio::test]
async fn metadata_guardrails(#[case] body: &str) {
    let environment = standard();
    let team = request(body);
    let error = environment
        .run(
            &team,
            &ordinary("creator"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 403, "{body}");
    assert!(detail.contains("Only proxy admins"), "{detail}");
}

struct RejectingValidator;

#[async_trait]
impl TeamMetadataValidator for RejectingValidator {
    fn is_async(&self) -> bool {
        true
    }

    async fn invoke(
        &self,
        _payload: &TeamMetadataValidationPayload,
        _timeout: ValidationTimeout,
    ) -> Result<JsonData, ValidatorFailure> {
        Ok(json(
            r#"{"valid":false,"error_message":"blocked metadata"}"#,
        ))
    }
}

#[tokio::test]
async fn metadata_validation_rejection() {
    let mut environment = standard();
    let registry = TeamMetadataValidatorRegistry::default();
    registry.set(Some(Arc::new(RejectingValidator)));
    environment.metadata_validators = registry;
    let team = request(r#"{"metadata":{"owner":"ops"},"team_alias":"validated"}"#);
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(detail.contains("blocked metadata"), "{detail}");
}

#[tokio::test]
async fn invalid_router_weights() {
    // the request model refuses this shape first, as LiteLLM's RouterSettingsDict validator does
    let rejected = NewTeamRequest::from_value(&json(
        r#"{"router_settings":{"weights":{"gpt-4":{"dep-1":-1}}}}"#,
    ))
    .unwrap_err();
    assert_eq!(rejected.to_string(), "router_settings.weights is invalid");
    // the preflight checks the weights again before the first row
    let mut team = request(r#"{"team_alias":"bad-weights"}"#);
    team.team.router_settings = Some(BTreeMap::from([(
        "weights".to_owned(),
        json(r#"{"gpt-4":{"dep-1":-1}}"#),
    )]));
    let environment = standard();
    let error = environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .unwrap_err();
    let (status, detail) = http_failure(&error);
    assert_eq!(status, 400);
    assert!(
        detail.contains("Invalid router weights. Replace or clear router_settings.weights."),
        "{detail}"
    );
    assert!(
        environment.backend.alias_actors.lock().unwrap().is_empty(),
        "no alias row"
    );
    assert!(
        environment.backend.inserted.lock().unwrap().is_none(),
        "no team row"
    );
}

#[tokio::test]
async fn soft_budget_below_max_is_allowed() {
    let environment = standard();
    let team = request(r#"{"max_budget":10,"soft_budget":9}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a soft budget strictly below the maximum");
}

#[tokio::test]
async fn row_defaults_for_absent_columns() {
    let environment = standard();
    let team = request(r#"{"team_alias":"defaults"}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with no optional columns");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("admins"),
        Some(&JsonData::Array(Vec::new())),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("members"),
        Some(&JsonData::Array(Vec::new())),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("models"),
        Some(&JsonData::Array(Vec::new())),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("blocked"),
        Some(&JsonData::Bool(false)),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("model_spend"),
        Some(&JsonData::Object(BTreeMap::new())),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("model_max_budget"),
        Some(&JsonData::Object(BTreeMap::new())),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("allow_team_guardrail_config"),
        Some(&JsonData::Bool(false)),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("members_with_roles"),
        Some(&JsonData::Array(Vec::new())),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("router_settings"),
        Some(&JsonData::Object(BTreeMap::new())),
        "{inserted:?}"
    );
}

#[tokio::test]
async fn defaults_fill_each_unset_field() {
    let mut environment = standard();
    environment.team_limits.default_team_params = Some(DefaultTeamParams {
        models: None,
        max_budget: None,
        budget_duration: None,
        tpm_limit: Some(5_i64),
        rpm_limit: Some(6_i64),
        team_member_permissions: Some(vec![String::from("can_manage")]),
        organization_id: Some(String::from("org-1")),
    });
    environment.backend.organization = Some(organization_json());
    let team = request(r#"{"team_alias":"filled"}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team filled from the configured defaults");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("organization_id"),
        Some(&JsonData::String(String::from("org-1"))),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("tpm_limit"),
        Some(&JsonData::Number(serde_json::Number::from(5_i64))),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("rpm_limit"),
        Some(&JsonData::Number(serde_json::Number::from(6_i64))),
        "{inserted:?}"
    );
    assert_eq!(
        inserted.get("team_member_permissions"),
        Some(&JsonData::Array(vec![JsonData::String(String::from(
            "can_manage"
        ))])),
        "{inserted:?}"
    );
}

#[tokio::test]
async fn default_budget_beats_the_legacy_list() {
    let mut environment = standard();
    environment.team_limits.default_team_params =
        Some(duration_default(None, Some(Decimal::from(5_i32))));
    environment.legacy = LegacyDefaults {
        default_team_settings: vec![TeamDefaultSettings {
            team_id: String::from("legacy-team"),
            max_budget: Some(Decimal::from(7_i32)),
        }],
    };
    let team = request(r#"{"team_alias":"default-budget"}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with the configured default budget");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("max_budget"),
        Some(&JsonData::Number(serde_json::Number::from(5_i32))),
        "{inserted:?}"
    );
}

#[tokio::test]
async fn legacy_budget_applies_when_unset() {
    let mut environment = standard();
    environment.legacy = LegacyDefaults {
        default_team_settings: vec![TeamDefaultSettings {
            team_id: String::from("legacy-team"),
            max_budget: Some(Decimal::from(7_i32)),
        }],
    };
    let team = request(r#"{"team_alias":"legacy-budget"}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with the legacy budget");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("max_budget"),
        Some(&JsonData::Number(serde_json::Number::from(7_i32))),
        "{inserted:?}"
    );
}

#[tokio::test]
async fn system_managed_metadata_keys_are_stripped() {
    let environment = standard();
    let team = request(r#"{"metadata":{"team_member_budget_id":"spoofed","owner":"ops"}}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with metadata");
    let inserted = environment.backend.inserted_team();
    let Some(JsonData::Object(metadata)) = inserted.get("metadata") else {
        panic!("the row carries its metadata");
    };
    assert_eq!(
        metadata.get("owner"),
        Some(&JsonData::String(String::from("ops")))
    );
    assert!(
        !metadata.contains_key("team_member_budget_id"),
        "{metadata:?}"
    );
}

#[tokio::test]
async fn explicit_null_member_budget_duration_suppresses_the_team_duration() {
    let environment = standard();
    let team = request(
        r#"{"team_member_budget":5,"team_member_budget_duration":null,"budget_duration":"1d"}"#,
    );
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a team with a member budget");
    let requests = environment.budget_writes.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].budget_duration, None,
        "an explicit null sends no member budget duration"
    );
}

#[tokio::test]
async fn output_estimates_in_metadata_are_admin_only() {
    let environment = standard();
    let team = request(r#"{"metadata":{"default_estimated_output_tokens":100}}"#);
    let error = environment
        .run(
            &team,
            &ordinary("creator"),
            &principal(false),
            &super::support::cipher(),
        )
        .await
        .unwrap_err();
    let (status, _) = http_failure(&error);
    assert_eq!(status, 403);
}

#[tokio::test]
async fn admin_without_organization_skips_the_user_ceiling() {
    let mut environment = standard();
    environment.cache = Arc::new(super::support::RecordingCache::with_user(Some(user_row(
        Some(Decimal::from(10_i32)),
    ))));
    let team = request(r#"{"max_budget":20}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("a proxy admin team skips the user ceiling");
    assert_eq!(environment.cache.read_count(), 0);
}
