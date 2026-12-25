#![cfg(test)]

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_models::decisions::Json;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;

use self::support::{
    FakeAlerts, FakeCache, FakeChecks, FakeModelTable, FakeReload, FakeStore, FakeTeamRows, Flag,
    access, caller, cipher, failing_cipher, opened, plain_user, proxy_admin, text,
};
use super::checks::NoMemberRouter;
use super::error::{CreateFailure, DB_NOT_CONNECTED};
use super::request::decode;
use super::response::{created_row, failure};
use super::service::{Dependencies, create_stored_model as create_model};
use crate::model_block::reload::WriteReload;
use crate::model_effective_fields::error::Refusal;
use crate::model_team_assignment::types::{ModelWriter, StoredDeployment, TeamAssignment};
use crate::model_write_fields::access::ModelWriteAccess;

mod postgres;
mod support;

struct Harness {
    table: FakeModelTable,
    checks: FakeChecks,
    attribution: Flag,
    alerts: FakeAlerts,
    cache: FakeCache,
    store: FakeStore,
    team_rows: FakeTeamRows,
    team_access: TeamAccess,
    cipher: DbCipher,
    caller: TeamCaller,
    connected: bool,
    store_model_in_db: bool,
    alerting: Vec<String>,
    environment: Option<String>,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            table: FakeModelTable::default(),
            checks: FakeChecks::default(),
            attribution: Flag { enabled: true },
            alerts: FakeAlerts::default(),
            cache: FakeCache::default(),
            store: FakeStore::present("team-1", Some(Vec::new())),
            team_rows: FakeTeamRows::with_team("team-1"),
            team_access: access(),
            cipher: cipher(),
            caller: proxy_admin(),
            connected: true,
            store_model_in_db: true,
            alerting: Vec::new(),
            environment: None,
        }
    }
}

impl Harness {
    fn writer(&self) -> ModelWriter<'_> {
        ModelWriter {
            table: &self.table,
            slot: None,
            cipher: &self.cipher,
            new_master_key: None,
            actor: self.caller.user_id.as_deref(),
        }
    }

    async fn create(
        &self,
        body: &str,
        reload: &mut dyn WriteReload,
    ) -> Result<StoredDeployment, CreateFailure> {
        let request = decode(body.as_bytes()).expect("the request decodes");
        let write_access = ModelWriteAccess {
            teams: &self.team_rows,
            team_access: &self.team_access,
        };
        let teams: TeamAssignment<'_, FakeStore> = TeamAssignment {
            store: Some(&self.store),
            deployments: None,
            access: Some(&self.team_access),
            cache: &self.cache,
            caller: &self.caller,
        };
        let dependencies = Dependencies {
            writer: self.connected.then(|| self.writer()),
            store_model_in_db: self.store_model_in_db,
            access: &write_access,
            member_router: None::<&NoMemberRouter>,
            teams,
            checks: &self.checks,
            attribution: &self.attribution,
            catalog: None,
            environment: self.environment.as_deref(),
            alerting: &self.alerting,
            alerts: &self.alerts,
        };
        create_model(&request, &self.caller, &dependencies, reload).await
    }
}

fn plain_body(model_name: &str, model: &str) -> String {
    format!(
        r#"{{"model_name":"{model_name}","litellm_params":{{"model":"{model}"}},"model_info":{{"id":"m-1"}}}}"#
    )
}

fn stored_text(row: &StoredDeployment, field: &str) -> String {
    match row.litellm_params.get(field) {
        Some(Json::Text(value)) => value.clone(),
        other => panic!("{field} is stored as text, not {other:?}"),
    }
}

fn assert_failure<'failure>(
    failure: &'failure CreateFailure,
    status: &str,
    error_type: &str,
) -> &'failure str {
    assert_eq!(failure.exception.code, status);
    assert_eq!(failure.exception.error_type, error_type);
    &failure.exception.message
}

fn assert_issue(issue: &BodyError, expected: &str) {
    assert_eq!(
        serde_json::to_string(issue).expect("the issue serializes"),
        expected
    );
}

#[tokio::test]
async fn create_stored_model() {
    let harness = Harness::default();
    let mut reload = FakeReload::live(&["m-1"]);
    let body = r#"{"model_name":"my-alias","litellm_params":{"model":"openai/gpt-4o","api_base":"https://api.example.com"},"model_info":{"id":"m-1","mode":"chat"}}"#;
    let row = harness
        .create(body, &mut reload)
        .await
        .expect("the row is created");
    assert_eq!(row.model_id, "m-1");
    assert_eq!(row.model_name, "my-alias");
    assert_eq!(row.model_info.get("mode"), Some(&text("chat")));
    assert_eq!(row.model_info.get("db_model"), Some(&Json::Bool(false)));
    assert_eq!(
        row.model_info.get("member_auto_router"),
        Some(&Json::Bool(false))
    );
    assert_eq!(reload.calls, 1);
    assert_eq!(harness.table.created().len(), 1);
    let written = created_row(&row, harness.caller.user_id.as_deref());
    assert_eq!(written.get("model_id"), Some(&text("m-1")));
    assert_eq!(written.get("created_by"), Some(&text("admin-user")));
    assert_eq!(written.get("created_at"), Some(&Json::Null));
    assert_eq!(written.get("updated_by"), Some(&text("admin-user")));
}

#[tokio::test]
async fn credential_encrypted() {
    let harness = Harness::default();
    let mut reload = FakeReload::live(&["m-1"]);
    let body = r#"{"model_name":"my-alias","litellm_params":{"model":"openai/gpt-4o","api_key":"sk-secret","litellm_credential_name":"my-cred"},"model_info":{"id":"m-1"}}"#;
    let row = harness
        .create(body, &mut reload)
        .await
        .expect("the row is created");
    let model = stored_text(&row, "model");
    let api_key = stored_text(&row, "api_key");
    let credential = stored_text(&row, "litellm_credential_name");
    assert_ne!(model, "openai/gpt-4o");
    assert_ne!(api_key, "sk-secret");
    assert_ne!(credential, "my-cred");
    assert_eq!(opened(&model).as_deref(), Some("openai/gpt-4o"));
    assert_eq!(opened(&api_key).as_deref(), Some("sk-secret"));
    assert_eq!(opened(&credential).as_deref(), Some("my-cred"));
}

#[tokio::test]
async fn a_pricing_override_is_not_echoed_in_model_info() {
    let harness = Harness::default();
    let mut reload = FakeReload::live(&["m-1"]);
    let body = r#"{"model_name":"my-alias","litellm_params":{"model":"openai/gpt-4o","input_cost_per_token":0.5},"model_info":{"id":"m-1"}}"#;
    let row = harness
        .create(body, &mut reload)
        .await
        .expect("the row is created");
    let price: Json = serde_json::from_str("0.5").expect("the price parses");
    assert_eq!(row.litellm_params.get("input_cost_per_token"), Some(&price));
    assert_eq!(
        row.model_info.get("input_cost_per_token"),
        None,
        "the stored model_info carries no server-derived price"
    );
}

#[tokio::test]
async fn reload_failure() {
    let harness = Harness::default();
    let mut reload = FakeReload::live(&[]);
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("a model this pod does not serve is a degraded create");
    let message = assert_failure(&failure, "500", "internal_server_error");
    assert!(
        message.contains("Model create was saved to the database"),
        "{message}"
    );
    assert_eq!(failure.exception.param, None);
    assert_eq!(
        harness.table.created().len(),
        1,
        "the database write is retained"
    );
}

#[tokio::test]
async fn gated_model_is_not_expected_live() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: Some(String::from("production")),
    };
    let mut reload = FakeReload::live(&[]);
    let body = r#"{"model_name":"my-alias","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"m-1","supported_environments":["staging"]}}"#;
    harness
        .create(body, &mut reload)
        .await
        .expect("a model gated to another environment owes this pod no liveness");
}

#[tokio::test]
async fn database_gate() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: false,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("no database client means no create");
    assert_eq!(
        assert_failure(&failure, "500", "auth_error"),
        DB_NOT_CONNECTED
    );
    assert_eq!(failure.exception.param.as_deref(), Some("None"));
}

#[tokio::test]
async fn a_non_admin_naming_no_team_is_refused() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: plain_user(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("only a proxy admin writes a model that names no team");
    assert_eq!(
        assert_failure(&failure, "403", "auth_error"),
        "only a proxy admin, or a team admin naming the team in model_info.team_id, can write models"
    );
    assert_eq!(harness.table.created().len(), 0);
}

#[tokio::test]
async fn view_only_callers_are_refused_first() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: caller("viewer", Some(UserRole::InternalUserViewer)),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("view-only users cannot manage models");
    assert_eq!(
        assert_failure(&failure, "403", "auth_error"),
        "view-only users cannot manage models"
    );
}

#[tokio::test]
async fn a_member_write_needs_a_registered_policy() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: plain_user(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let body = r#"{"model_name":"public-name","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"m-1","team_id":"team-1"}}"#;
    let failure = harness
        .create(body, &mut reload)
        .await
        .expect_err("no member auto-router policy is registered");
    let message = assert_failure(&failure, "400", "auth_error");
    assert!(message.contains("auto-router"), "{message}");
    assert_eq!(harness.table.created().len(), 0);
}

#[tokio::test]
async fn a_checks_proxy_exception_is_replayed_verbatim() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::refusing(
            Refusal {
                status: 400,
                error_type: Some(ProxyErrorTypes::ValidationError),
                param: Some(String::from("litellm_params.model")),
            },
            "complexity_router_config is not allowed on this model",
        ),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("the strategy check refuses");
    assert_eq!(
        assert_failure(&failure, "400", "validation_error"),
        "complexity_router_config is not allowed on this model"
    );
    assert_eq!(
        failure.exception.param.as_deref(),
        Some("litellm_params.model")
    );
}

#[tokio::test]
async fn a_ptu_http_exception_becomes_an_auth_error() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: false },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let body = r#"{"model_name":"ptu-model","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"m-1","team_id":"team-1","ptu_count":10,"cost_per_ptu_per_hour":2.0,"ptu_effective_from":"2026-01-01T00:00:00Z"}}"#;
    let failure = harness
        .create(body, &mut reload)
        .await
        .expect_err("PTU fields are refused while attribution is disabled");
    let message = assert_failure(&failure, "400", "auth_error");
    assert!(
        message.contains("PTU cost attribution is disabled"),
        "{message}"
    );
    assert_eq!(failure.exception.param.as_deref(), Some("None"));
}

#[tokio::test]
async fn the_store_gate_runs_after_auth_and_checks() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: false,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("storing is disabled");
    assert_eq!(
        assert_failure(&failure, "500", "auth_error"),
        super::error::STORAGE_DISABLED
    );
    assert_eq!(harness.table.created().len(), 0);
    assert_eq!(reload.calls, 0);
}

#[tokio::test]
async fn a_failed_write_answers_the_db_error() {
    let harness = Harness {
        table: FakeModelTable::failing(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("the insert fails");
    assert_eq!(
        assert_failure(&failure, "500", "auth_error"),
        super::error::WRITE_FAILED
    );
    assert_eq!(reload.calls, 0, "no reload runs after a failed write");
}

#[tokio::test]
async fn a_failing_cipher_is_a_swallowed_write_failure() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: failing_cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::idle();
    let failure = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect_err("the secret cannot be sealed");
    assert_eq!(
        assert_failure(&failure, "500", "auth_error"),
        super::error::WRITE_FAILED
    );
    assert_eq!(harness.table.created().len(), 0);
}

#[tokio::test]
async fn a_team_model_gets_an_internal_name_and_a_public_grant() {
    let harness = Harness::default();
    let mut reload = FakeReload::live(&["m-team"]);
    let body = r#"{"model_name":"public-name","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"m-team","team_id":"team-1"}}"#;
    let row = harness
        .create(body, &mut reload)
        .await
        .expect("the team deployment is stored");
    assert!(row.model_name.starts_with("model_name_team-1_"));
    assert_eq!(
        row.model_info.get("team_public_model_name"),
        Some(&text("public-name"))
    );
    assert_eq!(
        harness.store.appended(),
        vec![vec![String::from("public-name")]]
    );
    assert_eq!(
        harness.cache.seen().map(|cached| cached.models),
        Some(vec![
            String::from("all-proxy-models"),
            String::from("public-name")
        ])
    );
}

#[tokio::test]
async fn a_team_deleted_before_its_grant_answers_not_found() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::absent("team-1"),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: Vec::new(),
        environment: None,
    };
    let mut reload = FakeReload::live(&["m-team"]);
    let body = r#"{"model_name":"public-name","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"m-team","team_id":"team-1"}}"#;
    let failure = harness
        .create(body, &mut reload)
        .await
        .expect_err("the team grant fails after the row is written");
    assert_eq!(
        assert_failure(&failure, "404", "auth_error"),
        "Team not found, passed team_id=team-1"
    );
    assert_eq!(failure.exception.param.as_deref(), Some("None"));
    assert_eq!(
        harness.table.created().len(),
        1,
        "the row was written before the grant"
    );
    assert_eq!(reload.calls, 0);
}

#[tokio::test]
async fn a_slack_alert_failure_does_not_block_the_create() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::failing(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: vec![String::from("slack")],
        environment: None,
    };
    let mut reload = FakeReload::live(&["m-1"]);
    harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect("a failed alert is swallowed");
    assert_eq!(
        harness.alerts.sent(),
        vec![(String::from("my-alias"), String::from("my-alias"))]
    );
}

#[tokio::test]
async fn slack_is_not_alerted_unless_configured() {
    let harness = Harness {
        table: FakeModelTable::default(),
        checks: FakeChecks::default(),
        attribution: Flag { enabled: true },
        alerts: FakeAlerts::default(),
        cache: FakeCache::default(),
        store: FakeStore::present("team-1", Some(Vec::new())),
        team_rows: FakeTeamRows::with_team("team-1"),
        team_access: access(),
        cipher: cipher(),
        caller: proxy_admin(),
        connected: true,
        store_model_in_db: true,
        alerting: vec![String::from("email")],
        environment: None,
    };
    let mut reload = FakeReload::live(&["m-1"]);
    harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect("the row is created");
    assert!(harness.alerts.sent().is_empty());
}

#[test]
fn a_missing_model_name_is_one_validation_issue() {
    let issue = decode(br#"{"litellm_params":{"model":"openai/gpt-4o"}}"#)
        .expect_err("model_name is required");
    assert_issue(
        &issue,
        r#"{"type":"missing","loc":["body","model_name"],"msg":"Field required"}"#,
    );
}

#[test]
fn a_missing_litellm_model_is_one_validation_issue() {
    let issue = decode(br#"{"model_name":"my-alias","litellm_params":{}}"#)
        .expect_err("litellm_params.model is required");
    assert_issue(
        &issue,
        r#"{"type":"missing","loc":["body","litellm_params","model"],"msg":"Field required"}"#,
    );
}

#[test]
fn an_affinity_header_is_validated_with_a_value_error() {
    let issue = decode(
        br#"{"model_name":"my-alias","litellm_params":{"model":"m","provider_affinity_header":"bad header"}}"#,
    )
    .expect_err("a header name with a space is refused");
    assert_issue(
        &issue,
        r#"{"type":"value_error","loc":["body","litellm_params","provider_affinity_header"],"msg":"Value error, provider_affinity_header must be a valid HTTP header name"}"#,
    );
}

#[test]
fn a_string_max_retries_is_validated_with_a_value_error() {
    let issue =
        decode(br#"{"model_name":"my-alias","litellm_params":{"model":"m","max_retries":"abc"}}"#)
            .expect_err("a non-integer max_retries is refused");
    assert_issue(
        &issue,
        r#"{"type":"value_error","loc":["body","litellm_params"],"msg":"Value error, invalid literal for int() with base 10: 'abc'"}"#,
    );
}

#[tokio::test]
async fn generic_params_fill_their_false_defaults() {
    let harness = Harness::default();
    let mut reload = FakeReload::live(&["m-1"]);
    let row = harness
        .create(&plain_body("my-alias", "openai/gpt-4o"), &mut reload)
        .await
        .expect("the row is created");
    assert_eq!(
        row.litellm_params.get("use_in_pass_through"),
        Some(&Json::Bool(false))
    );
    assert_eq!(row.litellm_params.get("tpm"), None);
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
async fn a_refused_create_answers_the_openai_error_envelope() {
    let response = failure(&CreateFailure::http(
        400,
        "Authentication Error, x".to_owned(),
    ));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let text = String::from_utf8(body.to_vec()).expect("the body is utf8");
    assert_eq!(
        text,
        "{\"error\":{\"message\":\"Authentication Error, x\",\"type\":\"auth_error\",\"param\":\"None\",\"code\":\"400\"}}"
    );
}
