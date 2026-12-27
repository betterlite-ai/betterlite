#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::scim_role_settings::{self, load_scim_role_settings};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::{Section as _, default_user_teams, user_fields};
use betterlite_config::sso_user_sync;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use http::StatusCode;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use secrecy::SecretString;
use tokio::fs;
use tokio::sync::Barrier;
use tokio::time::timeout;
use tokio_postgres::{NoTls, error::SqlState};
use tracing::subscriber::set_default;

use super::{GROUP_PATCH, ProvisionError, Provisioner};
use crate::key_create_caller::CreateCaller;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::scim_records::group::{Group, Member, MemberKind};
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_management::fields::Fields;
use crate::user_management::{CreateEffects, CreateSettings};

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_UserTable" (
    user_id TEXT PRIMARY KEY CHECK (user_id <> 'fail'),
    user_email TEXT, sso_user_id TEXT
);
CREATE TABLE "LiteLLM_TeamTable" (team_id TEXT PRIMARY KEY, metadata JSONB);
INSERT INTO "LiteLLM_TeamTable" VALUES ('managed', '{"scim_managed": true}');
INSERT INTO "LiteLLM_UserTable" VALUES
    ('ann', 'shared', 'subject'), ('bob', 'shared', 'ann'), ('carol', 'c@mail', 'login');
"#;
const INSERT: &str = r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email) VALUES ($1, $2)"#;
const STRICT: &str = "litellm_settings:\n  scim_upsert_user: false";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    stores: RoutedStores,
    scim: scim_role_settings::Settings,
    sso: sso_user_sync::Settings,
    fields: user_fields::Settings,
    teams: default_user_teams::Settings,
    reset: BudgetResetSettings,
    zones: TimeZoneDatabase,
    race: Barrier,
    attempts: Mutex<Vec<String>>,
    failures: Mutex<Vec<SqlState>>,
}

impl Harness {
    async fn open(yaml: &str) -> Self {
        let url = Environment::parse_from(["provision"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
                .resolve()
                .await
                .unwrap();
        let config = fixture.options.config.clone();
        let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
        let env = BTreeMap::<String, String>::new();
        let (raw, _) = sso_user_sync::Raw::parse(yaml).unwrap();
        Self {
            fixture,
            stores: RoutedStores::writer_only(Arc::new(PostgresStore { pool: Some(pool) })),
            scim: load_scim_role_settings(yaml, &env).unwrap(),
            sso: raw.convert(&env).unwrap(),
            fields: user_fields::Settings::default(),
            teams: default_user_teams::Settings::default(),
            reset: BudgetResetSettings::default(),
            zones: TimeZoneDatabase::from_env(),
            race: Barrier::new(2),
            attempts: Mutex::default(),
            failures: Mutex::default(),
        }
    }

    fn service(&self) -> Provisioner<'_, Self> {
        let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
        Provisioner {
            stores: &self.stores,
            scim: &self.scim,
            effects: self,
            team_adder: self,
            org_adder: self,
            settings: CreateSettings {
                fields: &self.fields,
                defaults: self.sso.default_internal_user_params.as_ref(),
                teams: &self.teams,
                reset: &self.reset,
                zones: &self.zones,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
            },
        }
    }

    async fn close(self) {
        self.stores.writer.pool.as_ref().unwrap().close();
        self.fixture.close_async().await.unwrap();
    }
}

#[async_trait]
impl CreateEffects for Harness {
    type Error = tokio_postgres::Error;

    async fn object_permission(&self, fields: &mut Fields) -> Result<(), Self::Error> {
        assert_eq!(fields["table_name"], JsonData::String("user".to_owned()));
        Ok(())
    }

    async fn generate_user(&self, fields: &Fields) -> Result<Fields, Self::Error> {
        let JsonData::String(id) = &fields["user_id"] else {
            panic!("missing id")
        };
        assert_eq!(fields["user_email"], fields["user_id"]);
        self.attempts.lock().unwrap().push(id.clone());
        if id == "race" {
            self.race.wait().await;
        }
        let client = self.stores.writer.session().await.unwrap();
        if id == "fail" {
            // A new email match cannot satisfy the exact-id reread.
            client.execute(INSERT, &[&"different", id]).await?;
        }
        if let Err(error) = client.execute(INSERT, &[id, id]).await {
            self.failures
                .lock()
                .unwrap()
                .push(error.code().unwrap().clone());
            return Err(error);
        }
        Ok(fields.clone())
    }

    fn schedule_hook(&self, request: &NewUserRequest, _response: &Fields, auth: &UserAPIKeyAuth) {
        assert!(CreateCaller::from_auth(auth).unwrap().is_proxy_admin());
        assert!(!request.auto_create_key);
        assert!(request.user_alias.is_none());
        assert!(request.sso_user_id.is_none());
    }
}

#[async_trait]
impl TeamMemberAdder for Harness {
    async fn add_member(&self, _call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        panic!("unexpected team enrollment")
    }
}

#[async_trait]
impl OrganizationMemberAdder for Harness {
    async fn add_member(&self, _call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        panic!("unexpected organization enrollment")
    }
}

fn members(values: &[&str]) -> Vec<Member> {
    values
        .iter()
        .map(|value| Member {
            value: (*value).to_owned(),
            display: None,
            kind: MemberKind(match *value {
                "nested" => Some("Group".to_owned()),
                "device" => Some("Device".to_owned()),
                _ => None,
            }),
        })
        .collect()
}

fn group(values: &[&str]) -> Group {
    Group {
        schemas: Vec::new(),
        id: None,
        external_id: None,
        meta: None,
        display_name: "group".to_owned(),
        members: Some(members(values)),
    }
}

fn assert_placeholder(fields: &Fields, id: &str, via: &str, role: Option<&str>) {
    assert_eq!(fields["user_id"], JsonData::String(id.to_owned()));
    assert_eq!(fields["user_email"], fields["user_id"]);
    assert_eq!(fields["user_alias"], JsonData::Null);
    assert_eq!(
        fields["user_role"],
        role.map_or(JsonData::Null, |value| JsonData::String(value.to_owned()))
    );
    assert_eq!(
        fields["metadata"],
        JsonData::Object(Fields::from([(
            "created_via".to_owned(),
            JsonData::String(via.to_owned())
        )]))
    );
    assert_eq!(fields["key"], JsonData::String(String::new()));
}

#[tokio::test]
async fn extraction_preserves_order() {
    let harness = Harness::open("{}").await;
    let input = group(&["Z ", "nested", "login", "A", "carol", "Z "]);
    let result = harness
        .service()
        .extract_group_member_ids(&input)
        .await
        .unwrap();
    assert_eq!(result.existing_member_ids, ["carol", "carol"]);
    assert_eq!(result.all_member_ids, ["Z ", "carol", "A"]);
    assert_eq!(result.created_users.len(), 2);
    assert_placeholder(
        &result.created_users[0],
        "Z ",
        "scim_group_membership",
        Some("internal_user_viewer"),
    );
    assert_placeholder(
        &result.created_users[1],
        "A",
        "scim_group_membership",
        Some("internal_user_viewer"),
    );
    assert_eq!(*harness.attempts.lock().unwrap(), ["Z ", "A"]);
    harness.close().await;
}

#[rstest]
#[case::strict(STRICT, &["first", "second"], "first")]
#[case::ambiguous("{}", &["first", "shared", "ann"], "shared")]
#[case::priority(STRICT, &["first", "ann", "shared"], "ann")]
#[case::empty("{}", &["first", "shared", " "], "empty")]
#[tokio::test]
async fn preflight_prevents_all_writes(
    #[case] yaml: &str,
    #[case] values: &[&str],
    #[case] detail: &str,
) {
    let harness = Harness::open(yaml).await;
    let error = harness
        .service()
        .extract_group_member_ids(&group(values))
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    let reason = error.to_string();
    assert!(reason.contains(detail), "{reason}");
    assert!(match error {
        ProvisionError::Unknown { .. } => detail == "first",
        ProvisionError::Ambiguous { .. } => matches!(detail, "ann" | "shared"),
        ProvisionError::Identity(_) => detail == "empty",
        ProvisionError::Missing { .. } | ProvisionError::Lookup(_) => false,
    });
    assert!(harness.attempts.lock().unwrap().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn only_the_insert_winner_creates() {
    let harness = Harness::open("{}").await;
    let service = harness.service();
    let input = members(&["race", "login", "race"]);
    let (left, right) = timeout(Duration::from_secs(10), async {
        let resolve = || Box::pin(service.resolve_group_member_ids(&input, GROUP_PATCH));
        tokio::join!(resolve(), resolve())
    })
    .await
    .unwrap();
    let mut results = [left.unwrap(), right.unwrap()];
    results.sort_by_key(|result| result.created_users.len());
    let [loser, winner] = results;
    assert!(loser.created_users.is_empty());
    assert_eq!(loser.existing_member_ids, ["carol"]);
    assert_eq!(loser.all_member_ids, ["race", "carol"]);
    assert_eq!(winner.all_member_ids, loser.all_member_ids);
    assert_eq!(winner.created_users.len(), 1);
    assert_placeholder(
        &winner.created_users[0],
        "race",
        "scim_group_patch",
        Some("internal_user_viewer"),
    );
    assert_eq!(
        *harness.failures.lock().unwrap(),
        [SqlState::UNIQUE_VIOLATION]
    );
    harness.close().await;
}

#[tokio::test]
async fn retry_keeps_earlier_writes() {
    let harness = Harness::open("{}").await;
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    let guard = set_default(subscriber);
    let input = group(&[
        "nested", "device", "managed", "saved", "fail", "later", "saved",
    ]);
    let service = harness.service();
    let error = service.extract_group_member_ids(&input).await.unwrap_err();
    drop(guard);
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(matches!(error, ProvisionError::Missing { user_id } if user_id == "fail"));
    assert_eq!(
        *harness.failures.lock().unwrap(),
        [SqlState::CHECK_VIOLATION]
    );
    assert_eq!(*harness.attempts.lock().unwrap(), ["saved", "fail"]);
    let saved = group(&["saved"]);
    let retry = service.extract_group_member_ids(&saved).await.unwrap();
    assert_eq!(retry.existing_member_ids, ["saved"]);
    let lines = fs::read_to_string(log.path()).await.unwrap();
    assert!(lines.contains("value=nested reason=nested_group"));
    assert!(lines.contains("value=device reason=non_user_type"));
    assert!(lines.contains("value=managed reason=existing_team"));
    assert_eq!(lines.matches("creating placeholder").count(), 3);
    assert!(lines.contains("failed to create user user_id=fail"));
    let later = lines.find("user_id=later").unwrap();
    assert!(later < lines.find("created user user_id=saved").unwrap());
    harness.close().await;
}

#[rstest]
#[case::absent("{}", Some("internal_user_viewer"))]
#[case::missing(
    "litellm_settings:\n  default_internal_user_params: {models: [m]}",
    None
)]
#[case::null(
    "litellm_settings:\n  default_internal_user_params: {user_role: null}",
    None
)]
#[case::admin(
    "litellm_settings:\n  default_internal_user_params: {user_role: proxy_admin}",
    Some("proxy_admin")
)]
#[tokio::test]
async fn direct_creation_defaults(#[case] yaml: &str, #[case] role: Option<&str>) {
    let harness = Harness::open(yaml).await;
    let created = harness
        .service()
        .create_user_if_not_exists("New", None)
        .await
        .unwrap();
    assert_placeholder(&created, "New", "scim_group", role);
    assert!(
        harness
            .service()
            .create_user_if_not_exists("New", None)
            .await
            .is_none()
    );
    harness.close().await;
}

#[tokio::test]
async fn invalid_role_is_retryable() {
    let harness =
        Harness::open("litellm_settings:\n  default_internal_user_params: {user_role: org_admin}")
            .await;
    let error = harness
        .service()
        .extract_group_member_ids(&group(&["missing"]))
        .await
        .unwrap_err();
    assert!(matches!(error, ProvisionError::Missing { .. }));
    assert!(harness.attempts.lock().unwrap().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn absent_members_need_a_database() {
    let harness = Harness::open(STRICT).await;
    let mut input = group(&[]);
    input.members = None;
    let mut service = harness.service();
    let result = service.extract_group_member_ids(&input).await.unwrap();
    assert!(result.all_member_ids.is_empty());
    assert!(result.created_users.is_empty());
    assert!(result.existing_member_ids.is_empty());
    let disconnected = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    service.stores = &disconnected;
    let error = service.extract_group_member_ids(&input).await.unwrap_err();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.to_string(), "No database connected");
    let reread = service
        .ensure_group_member_user("absent", GROUP_PATCH)
        .await
        .unwrap_err();
    assert!(matches!(reread, ProvisionError::Lookup(_)));
    assert_eq!(reread.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    harness.close().await;
}

#[tokio::test]
async fn strict_mode_admits_known_ids() {
    let harness = Harness::open(STRICT).await;
    let service = harness.service();
    let input = group(&["nested", "login", "carol"]);
    let result = service.extract_group_member_ids(&input).await.unwrap();
    assert_eq!(result.existing_member_ids, ["carol", "carol"]);
    assert_eq!(result.all_member_ids, ["carol"]);
    assert!(result.created_users.is_empty());
    assert!(harness.attempts.lock().unwrap().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn trimmed_conflict_is_not_a_winner() {
    let harness = Harness::open("{}").await;
    let service = harness.service();
    let input = group(&[" carol "]);
    let error = service.extract_group_member_ids(&input).await.unwrap_err();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(error.to_string().contains("' carol '"));
    assert!(harness.attempts.lock().unwrap().is_empty());
    harness.close().await;
}
