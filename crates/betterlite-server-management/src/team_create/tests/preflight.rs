use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::team_fields::ValidationTimeout;
use betterlite_config::sections::team_limits::DefaultTeamParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use rust_decimal::Decimal;

use crate::team_fields::metadata::TeamMetadataValidationPayload;
use crate::team_fields::python_validator::ValidatorFailure;
use crate::team_fields::validation::{TeamMetadataValidator, TeamMetadataValidatorRegistry};

use super::super::error::TeamCreateError;
use super::super::preflight;
use super::support::{
    Environment, FakeBackend, admin, json, ordinary, organization, principal, request, user_row,
};

fn detail_text(error: &TeamCreateError) -> String {
    error.to_string()
}

fn http_failure(error: &TeamCreateError) -> (u16, String) {
    match error {
        TeamCreateError::Http { status, detail } => (*status, detail.to_string()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure { .. } => {
            panic!("expected an HTTPException, got {error:?}")
        }
    }
}

fn standard() -> Environment {
    Environment::new(FakeBackend::with_database())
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

#[tokio::test]
async fn each_negative_or_nonfinite_budget() {
    for field in ["max_budget", "team_member_budget", "soft_budget"] {
        let body = format!(r#"{{"{field}":-1}}"#);
        let environment = standard();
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
    for (amount, received) in [
        (GuardAmount::Nan, "nan"),
        (GuardAmount::PositiveInfinity, "inf"),
        (GuardAmount::NegativeInfinity, "-inf"),
    ] {
        let error = preflight::validate_budget_amount("max_budget", Some(amount)).unwrap_err();
        let (status, _) = http_failure(&error);
        assert_eq!(status, 400);
        assert!(
            detail_text(&error).contains(&format!(
                "max_budget must be a non-negative finite number. Received: {received}"
            )),
            "{}",
            detail_text(&error)
        );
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

#[tokio::test]
async fn soft_budget_equal_or_above() {
    for (soft, maximum) in [("10", "10"), ("11", "10")] {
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
}

#[tokio::test]
async fn soft_budget_without_explicit_max() {
    let mut environment = standard();
    environment.team_limits.default_team_params = Some(DefaultTeamParams {
        max_budget: Some(Decimal::from(5)),
        ..DefaultTeamParams::default()
    });
    let team = request(r#"{"soft_budget":10}"#);
    environment
        .run(&team, &admin(), &principal(true), &super::support::cipher())
        .await
        .expect("the comparison runs before the configured max_budget default");
    let inserted = environment.backend.inserted_team();
    assert_eq!(
        inserted.get("max_budget"),
        Some(&JsonData::Number(5.into()))
    );
}

#[tokio::test]
async fn invalid_durations() {
    for body in [
        r#"{"budget_duration":"nonsense"}"#,
        r#"{"team_member_budget_duration":"nonsense"}"#,
    ] {
        let environment = standard();
        let team = request(body);
        let error = environment
            .run(&team, &admin(), &principal(true), &super::support::cipher())
            .await
            .unwrap_err();
        let (status, _) = http_failure(&error);
        assert_eq!(status, 400, "{body}");
    }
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
    for _ in 0..2 {
        let team = request(r#"{"team_alias":"shared-alias"}"#);
        environment
            .run(&team, &admin(), &principal(true), &super::support::cipher())
            .await
            .expect("no duplicate alias guard");
    }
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
        Some(Decimal::from(10)),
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
        Some(Decimal::from(10)),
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

#[tokio::test]
async fn metadata_guardrails() {
    for body in [
        r#"{"allowed_passthrough_routes":["/v1/chat/completions"]}"#,
        r#"{"disable_global_guardrails":true}"#,
    ] {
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
    let environment = standard();
    let team = request(r#"{"router_settings":{"weights":{"gpt-4":{"dep-1":-1}}}}"#);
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
}
