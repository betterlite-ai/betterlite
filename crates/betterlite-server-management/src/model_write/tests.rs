#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::json_body::decode_body;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use rstest::rstest;
use secrecy::SecretString;

use super::error::Failure;
use super::members::{MemberEdit, Members, objects::Objects};
use super::{Audit, DeleteRequest, Runtime, Service};
use super::{dump, params};
use crate::access_group_sync::cache::AccessGroupCache;
use crate::member_router_writes::dependencies::{DependencyObjectRows as _, MemberCatalog};
use crate::member_router_writes::fixtures::wiring::{admission, model_context};
use crate::member_router_writes::fixtures::{caller, deployment};
use crate::model_allowlist_rename::cache::AllowlistCache;
use crate::model_capability_slot::SlotError;
use crate::model_capability_slot::fixtures::postgres::Database;
use crate::model_effective_fields::decrypted_model;
use crate::model_effective_fields::error::ModelFieldError;
use crate::model_patch::request::decode;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_reload::cache::ReconcileOutcome;
use crate::model_team_assignment::json::{object_field, text_field};
use crate::model_team_assignment::store::deployment_from_row;
use crate::model_team_assignment::types::{ModelEviction, PreparedUpdate, StoredDeployment};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::model_write_fields::member::{MemberRouterWrite as _, MemberWrite};
use crate::model_write_fields::teams::TeamRows as _;
use crate::model_write_fields::teams::WriterTeamRows;
use crate::team_fields::rows::TeamObjectCache;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

const SEED: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable" (model_id, model_name, litellm_params, model_info, created_by, updated_by)
VALUES ('saved','original','{"model":"openai/gpt-4o","rpm":5,"api_key":"sealed","old_extra":1}','{"id":"saved","db_model":true}', 'owner','owner');
INSERT INTO "LiteLLM_AccessGroupTable" (access_group_id,access_group_name,access_model_names)
VALUES ('group','test',ARRAY['original']);
UPDATE "LiteLLM_TeamTable" SET models=ARRAY['original'],members_with_roles='[{"role":"admin","user_id":"actor"}]' WHERE team_id='team';
"#;
const RENAME: &str = r#"{"model_info":{"id":"saved","team_id":"forged"},"model_name":"renamed","litellm_params":{"rpm":0,"api_key":null},"blocked":true}"#;

struct World {
    db: Database,
    lock: ModelReconcileLock,
    teams: WriterTeamRows,
    roles: TeamAccess,
    availability: Availability,
    caller: TeamCaller,
    events: Mutex<Vec<String>>,
    audits: Mutex<Vec<Audit>>,
    catalog: DeploymentCatalog,
    live: BTreeSet<String>,
    enabled: bool,
    marker: Option<bool>,
}

struct NoRoles;

#[async_trait]
impl OrgRoles for NoRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("storage-test-key")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

impl World {
    async fn new() -> Self {
        let db = Database::new().await;
        db.execute(SEED).await;
        let teams = WriterTeamRows {
            writer: Arc::new(db.store.clone()),
        };
        Self {
            db,
            teams,
            lock: ModelReconcileLock::default(),
            roles: TeamAccess {
                org_roles: Arc::new(NoRoles),
            },
            availability: Availability::default(),
            caller: TeamCaller {
                user_id: Some("actor".to_owned()),
                user_role: Some(UserRole::ProxyAdmin),
                team_id: None,
                team_service_account: false,
            },
            events: Mutex::default(),
            audits: Mutex::default(),
            catalog: DeploymentCatalog::default(),
            live: BTreeSet::from(["saved".to_owned()]),
            enabled: true,
            marker: None,
        }
    }

    fn service(&self) -> Service<'_, Self> {
        let client = PrismaClient {
            writer: &self.db.store,
            reader: &self.db.store,
            availability: &self.availability,
        };
        let repository = ModelRepository::new(
            Some(client),
            redis_config_change_publisher(None),
            None,
            cipher(),
        );
        Service {
            repository,
            access: ModelWriteAccess {
                teams: &self.teams,
                team_access: &self.roles,
            },
            cache: self,
            caller: &self.caller,
            lock: &self.lock,
            eviction: self,
            runtime: self,
            enabled: self.enabled,
            environment: Some("production"),
            cipher: cipher(),
            redis: None,
        }
    }

    async fn update(&self, body: &str) -> Result<Option<JsonObject>, Failure> {
        let request = decode(body.as_bytes()).unwrap();
        let raw = decode_body(body.as_bytes()).unwrap();
        self.service().update(&request, &raw, None).await
    }

    async fn names(&self) -> (Vec<String>, Vec<String>) {
        let row=self.db.store.session().await.unwrap().query_one(
            r#"SELECT access_model_names, models FROM "LiteLLM_AccessGroupTable" CROSS JOIN "LiteLLM_TeamTable" WHERE team_id='team'"#,&[]).await.unwrap();
        (row.get(0), row.get(1))
    }

    async fn team_model(&mut self) {
        self.db.execute(r#"UPDATE "LiteLLM_ProxyModelTable" SET model_name='model_name_team_saved',model_info='{"id":"saved","team_id":"team","team_public_model_name":"original"}'"#).await;
        self.caller.user_role = Some(UserRole::InternalUser);
    }
}

impl ModelEviction for World {
    fn remove_catalog_entries(&self, model_ids: &BTreeSet<String>) {
        self.lock.try_lock().unwrap_err();
        assert_eq!(model_ids, &BTreeSet::from(["saved".to_owned()]));
        self.events.lock().unwrap().push("catalog".to_owned());
    }
    fn delete_deployment(&self, model_id: &str) {
        self.lock.try_lock().unwrap_err();
        self.events
            .lock()
            .unwrap()
            .push(format!("remove {model_id}"));
    }
}

#[async_trait]
impl Runtime for World {
    fn snapshot(&self) -> Option<Arc<DeploymentCatalog>> {
        Some(Arc::new(self.catalog.clone()))
    }
    fn strategy(
        &self,
        _cipher: &DbCipher,
        _existing: &StoredDeployment,
        _incoming: Option<&JsonObject>,
        member: bool,
    ) -> Result<Option<bool>, ModelFieldError> {
        Ok(if member { Some(true) } else { self.marker })
    }
    async fn reload(&self) -> ReconcileOutcome {
        self.events.lock().unwrap().push("reload".to_owned());
        ReconcileOutcome {
            still_desired: None,
            live_after: Some(self.live.clone()),
        }
    }
    fn schedule(&self, entry: Audit) {
        self.events.lock().unwrap().push("audit".to_owned());
        self.audits.lock().unwrap().push(entry);
    }
}

impl AccessGroupCache for World {
    fn delete_access_group(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        self.events.lock().unwrap().push(access_group_id.to_owned());
        ready(Ok(()))
    }
}
impl AllowlistCache for World {
    fn evict_and_broadcast(
        &self,
        cache_keys: &[String],
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        self.events.lock().unwrap().extend_from_slice(cache_keys);
        ready(Ok(()))
    }
}
#[async_trait]
impl TeamObjectCache for World {
    async fn store_team(
        &self,
        team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        drop(self.lock.try_lock().unwrap());
        self.events
            .lock()
            .unwrap()
            .push(format!("refresh {team_id}"));
        Ok(())
    }
}

#[tokio::test]
async fn update_model_name() {
    let world = World::new().await;
    let row = world.update(RENAME).await.unwrap().unwrap();
    assert_eq!(text_field(&row, "model_name"), Some("renamed"));
    assert_eq!(row.get("blocked"), Some(&Json::Bool(false)));
    let params = object_field(&row, "litellm_params").unwrap();
    assert_eq!(text_field(params, "api_key"), Some("sealed"));
    assert_eq!(text_field(params, "model"), Some("openai/gpt-4o"));
    assert_eq!(
        params.get("rpm"),
        Some(&serde_json::from_str::<Json>("0").unwrap())
    );
    assert!(!params.contains_key("old_extra"));
    assert_eq!(params.get("use_in_pass_through"), Some(&Json::Bool(false)));
    assert_eq!(
        world.names().await,
        (vec!["renamed".to_owned()], vec!["renamed".to_owned()])
    );
    assert_eq!(
        *world.events.lock().unwrap(),
        ["group", "team_id:team", "reload", "audit"]
    );
    let audits = world.audits.lock().unwrap();
    let event = audits.first().unwrap();
    assert_eq!(event.action, AuditAction::Updated);
    assert_eq!(event.actor.as_deref(), Some("actor"));
    assert_eq!(event.id, "saved");
    assert!(event.before.contains("original"));
    assert!(event.after.as_ref().unwrap().contains("renamed"));
}

#[tokio::test]
async fn delete_model() {
    let world = World::new().await;
    let request: DeleteRequest = decode_body(br#"{"id":"saved"}"#).unwrap();
    let result = world.service().delete(&request.id).await.unwrap();
    assert_eq!(result.message, "Model: saved deleted successfully");
    assert_eq!(world.db.count().await, 0);
    assert_eq!(
        *world.events.lock().unwrap(),
        ["catalog", "remove saved", "group", "audit"]
    );
    assert!(world.names().await.0.is_empty());
    let missing = world.service().delete("saved").await.unwrap_err();
    assert_eq!(missing.public().exception.code, "400");
    let audits = world.audits.lock().unwrap();
    let entry = audits.first().unwrap();
    assert_eq!(entry.action, AuditAction::Deleted);
    assert!(entry.before.contains("original"));
    assert_eq!(entry.after, None);
}

#[tokio::test]
async fn team_model_delete() {
    let mut world = World::new().await;
    world.team_model().await;
    world.service().delete("saved").await.unwrap();
    assert!(world.names().await.1.is_empty());
    assert_eq!(
        *world.events.lock().unwrap(),
        ["catalog", "remove saved", "refresh team", "audit"]
    );
}

#[tokio::test]
async fn native_license_checks_and_paid_tier_quotas_are_absent_the_mit_behavior_is_ava() {
    let mut world = World::new().await;
    world.team_model().await;
    let row = world.update(RENAME).await.unwrap().unwrap();
    assert_eq!(
        text_field(&row, "model_name"),
        Some("model_name_team_saved")
    );
    assert_eq!(
        text_field(object_field(&row, "model_info").unwrap(), "team_id"),
        Some("team")
    );
    assert_eq!(*world.events.lock().unwrap(), ["reload", "audit"]);
}

#[tokio::test]
async fn rollback_before_publication() {
    let world = World::new().await;
    world
        .db
        .execute(r#"ALTER TABLE "LiteLLM_ProxyModelTable" ADD CHECK (model_name='original')"#)
        .await;
    assert_eq!(
        world
            .update(RENAME)
            .await
            .unwrap_err()
            .public()
            .exception
            .code,
        "400"
    );
    assert!(world.events.lock().unwrap().is_empty());
    let original = world.service().find("saved").await.unwrap();
    assert_eq!(original.fields.model_name, "original");
    assert_eq!(original.fields.updated_by.as_deref(), Some("owner"));
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let mut world = World::new().await;
    world.marker = Some(false);
    world.db.execute(r#"UPDATE "LiteLLM_ProxyModelTable" SET model_info='{"id":"saved","member_auto_router":true,"other":2}'"#).await;
    let row=world.update(r#"{"model_info":{"id":"saved"},"litellm_params":{"model":"openai/gpt-4o-mini","api_key":"new-key"}}"#).await.unwrap().unwrap();
    let params = object_field(&row, "litellm_params").unwrap();
    assert_ne!(text_field(params, "api_key"), Some("new-key"));
    assert_eq!(
        decrypted_model(&cipher(), params.get("api_key")).as_deref(),
        Some("new-key")
    );
    let stored = world.service().find("saved").await.unwrap();
    assert_eq!(stored.fields.updated_by.as_deref(), Some("actor"));
    let info = object_field(&row, "model_info").unwrap();
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(false)));
    assert!(info.contains_key("other"));
    assert_eq!(row, dump(&stored).unwrap());
    assert!(
        !world
            .audits
            .lock()
            .unwrap()
            .first()
            .unwrap()
            .after
            .as_ref()
            .unwrap()
            .contains("new-key")
    );
}

#[tokio::test]
async fn postgres_failure_effects() {
    let world = World::new().await;
    world
        .db
        .execute(
            r#"ALTER TABLE "LiteLLM_TeamTable" ADD CHECK (models = ARRAY['original']::text[])"#,
        )
        .await;
    assert_eq!(
        world
            .update(RENAME)
            .await
            .unwrap_err()
            .public()
            .exception
            .code,
        "400"
    );
    assert_eq!(
        world
            .service()
            .find("saved")
            .await
            .unwrap()
            .fields
            .model_name,
        "renamed"
    );
    assert_eq!(
        world.names().await,
        (vec!["renamed".to_owned()], vec!["original".to_owned()])
    );
    assert_eq!(*world.events.lock().unwrap(), ["group"]);
}

#[tokio::test]
async fn delete_cleanup_failure_is_after_eviction() {
    let world = World::new().await;
    world.db.execute(r#"ALTER TABLE "LiteLLM_AccessGroupTable" ADD CHECK (cardinality(access_model_names)>0)"#).await;
    assert_eq!(
        world
            .service()
            .delete("saved")
            .await
            .unwrap_err()
            .public()
            .exception
            .code,
        "400"
    );
    assert_eq!(world.db.count().await, 0);
    assert_eq!(*world.events.lock().unwrap(), ["catalog", "remove saved"]);
}

#[tokio::test]
async fn configured_sibling_keeps_grants() {
    let mut world = World::new().await;
    world.catalog.push(
        DeploymentSpec::new(
            "original".to_owned(),
            JsonObject::new(),
            JsonObject::new(),
            JsonObject::new(),
            || "sibling".to_owned(),
        )
        .unwrap(),
    );
    world.live.insert("sibling".to_owned());
    world.update(RENAME).await.unwrap().unwrap();
    let both = vec!["original".to_owned(), "renamed".to_owned()];
    assert_eq!(world.names().await, (both.clone(), both));
}

#[tokio::test]
async fn authorization_precedes_disabled_storage() {
    let mut world = World::new().await;
    world.enabled = false;
    world.caller.user_role = Some(UserRole::InternalUser);
    let error = world
        .service()
        .delete("saved")
        .await
        .unwrap_err()
        .public()
        .exception;
    assert_eq!(error.code, "403");
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(
        world
            .update(RENAME)
            .await
            .unwrap_err()
            .public()
            .exception
            .code,
        "403"
    );
    assert!(world.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disabled_storage_keeps_the_row() {
    let mut world = World::new().await;
    world.enabled = false;
    assert_eq!(
        world
            .update(r#"{"model_info":{"id":"saved"}}"#)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        world
            .service()
            .delete("saved")
            .await
            .unwrap_err()
            .public()
            .exception
            .code,
        "500"
    );
    assert!(world.events.lock().unwrap().is_empty());
    assert_eq!(world.db.count().await, 1);
}

#[tokio::test]
async fn degraded_reload_keeps_audited_update() {
    let mut world = World::new().await;
    world.live.clear();
    let error = world.update(RENAME).await.unwrap_err().public().exception;
    assert_eq!(error.code, "500");
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.param, None);
    assert_eq!(
        *world.events.lock().unwrap(),
        ["group", "team_id:team", "reload", "audit"]
    );
    assert_eq!(
        world
            .service()
            .find("saved")
            .await
            .unwrap()
            .fields
            .model_name,
        "renamed"
    );
}

#[rstest]
#[case::credential(
    r#"{"litellm_credential_name":"forbidden"}"#,
    "litellm_credential_name"
)]
#[case::tags(
    r#"{"aws_session_tags":[{"Key":"project","Value":"x"}]}"#,
    "aws_session_tags"
)]
#[tokio::test]
async fn team_admin_cannot_add_secrets(#[case] fields: &str, #[case] param: &str) {
    let mut world = World::new().await;
    world.team_model().await;
    let body = format!(r#"{{"model_info":{{"id":"saved"}},"litellm_params":{fields}}}"#);
    let error = world.update(&body).await.unwrap_err().public().exception;
    assert_eq!(error.code, "403");
    assert_eq!(error.param.as_deref(), Some(param));
    assert!(world.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_targets() {
    let mut world = World::new().await;
    world
        .catalog
        .push(deployment("static", "openai/gpt-4o").unwrap());
    assert!(matches!(world.update("{}").await, Err(Failure::Id)));
    assert!(matches!(
        world.update(r#"{"model_info":{"id":"unknown"}}"#).await,
        Err(Failure::Missing)
    ));
    assert!(matches!(
        world
            .update(r#"{"model_info":{"id":"generated-id"}}"#)
            .await,
        Err(Failure::Config)
    ));
    assert!(matches!(
        world.update(r#"{"model_info":{"id":"saved"}}"#).await,
        Err(Failure::Params)
    ));
    assert!(world.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn orphan_cleanup_is_admin_only() {
    let mut world = World::new().await;
    world.team_model().await;
    world.db.execute(r#"DELETE FROM "LiteLLM_TeamTable""#).await;
    let denied = world.service().delete("saved").await.unwrap_err();
    assert_eq!(denied.public().exception.code, "403");
    world.caller.user_role = Some(UserRole::ProxyAdmin);
    let missing = world.update(RENAME).await.unwrap_err();
    assert_eq!(missing.public().exception.code, "400");
    world.service().delete("saved").await.unwrap();
    assert_eq!(world.db.count().await, 0);
}

#[tokio::test]
async fn allowed_environment_and_actor_defaults() {
    let mut world = World::new().await;
    world.live.clear();
    world.caller.user_id = None;
    world.db.execute(r#"UPDATE "LiteLLM_ProxyModelTable" SET model_info='{"supported_environments":["staging"]}'"#).await;
    let row = world.update(RENAME).await.unwrap().unwrap();
    assert_eq!(text_field(&row, "updated_by"), Some("default_user_id"));
    assert_eq!(world.audits.lock().unwrap().first().unwrap().actor, None);
}

#[test]
fn capability_errors_keep_their_status() {
    let conflict = Failure::Slot(SlotError::Stale).public();
    assert_eq!(conflict.exception.code, "409");
    let db = Failure::Slot(SlotError::Database(DbError::NoDbConnected)).public();
    assert_eq!(db.exception.code, "400");
}

#[tokio::test]
async fn parent_grants_read_under_transaction() {
    let world = World::new().await;
    world.db.execute(r#"
INSERT INTO "LiteLLM_TeamMembership" (user_id,team_id) VALUES ('actor','team');
INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('budget','actor','actor');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,models,created_by,updated_by)
VALUES ('company','org','budget',ARRAY['original'],'actor','actor');
INSERT INTO "LiteLLM_ProjectTable" (project_id,team_id,models,created_by,updated_by)
VALUES ('project','team',ARRAY['original'],'actor','actor');"#).await;
    let mut session = world.db.store.session().await.unwrap();
    let tx = session.transaction().await.unwrap();
    let rows = Objects(&tx);
    let membership = rows
        .team_membership("actor", "team")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(membership.user_id, "actor");
    let org = rows.organization("company").await.unwrap().unwrap();
    assert_eq!(org.organization_id.as_deref(), Some("company"));
    let project = rows.project("project").await.unwrap().unwrap();
    assert_eq!(project.project_id, "project");
    tx.rollback().await.unwrap();
}

const MEMBER: &str = r#"
UPDATE "LiteLLM_TeamTable" SET members_with_roles='[{"role":"user","user_id":"actor"}]',
team_member_permissions=ARRAY['/auto_router/manage'], models=ARRAY['target','original'];
UPDATE "LiteLLM_ProxyModelTable" SET created_by='actor', litellm_params='{"model":"auto_router/complexity_router"}';"#;
const TUNE: &str = r#"{"model_info":{"id":"saved"},"litellm_params":{"complexity_router_config":{"tiers":{"SIMPLE":"target"}}}}"#;

struct RouterFixture {
    world: World,
    actor: UserAPIKeyAuth,
    aliases: AliasMap,
    groups: RoutingGroupIndex,
}

impl RouterFixture {
    async fn new() -> Self {
        let mut world = World::new().await;
        world.team_model().await;
        world.db.execute(MEMBER).await;
        world
            .catalog
            .push(deployment("target", "openai/gpt-4o").unwrap());
        world.live.insert("generated-id".to_owned());
        let auth = r#"{"user_id":"actor","team_id":"team","user_role":"internal_user"}"#;
        Self {
            world,
            actor: caller(&serde_json::from_str(auth).unwrap()).unwrap(),
            aliases: AliasMap::default(),
            groups: RoutingGroupIndex::default(),
        }
    }

    fn catalog(&self) -> MemberCatalog<'_> {
        MemberCatalog {
            catalog: &self.world.catalog,
            model_group_alias: &self.aliases,
            routing_groups: &self.groups,
            inferred_provider: &|_: &str| None,
        }
    }

    fn members<'request>(
        &'request self,
        catalog: &'request MemberCatalog<'request>,
        checks: &'request TeamAdmission<'request>,
        cipher: &'request DbCipher,
    ) -> Members<'request> {
        Members {
            actor: &self.actor,
            catalog,
            admission: checks,
            lookup: None,
            cipher,
            store: &self.world.db.store,
        }
    }

    async fn approved<'request>(
        &self,
        members: &Members<'request>,
        raw: &JsonObject,
    ) -> (MemberEdit<'request>, PreparedUpdate, JsonObject) {
        let world = &self.world;
        let team = world.teams.find_team("team").await.unwrap().unwrap();
        let row = world.service().find("saved").await.unwrap();
        let existing = dump(&row).unwrap();
        let write = MemberWrite::Update {
            patch: raw,
            existing: &existing,
        };
        let edit = members
            .authorize(&world.caller, &team, write)
            .await
            .unwrap();
        let model = deployment_from_row(&row).unwrap();
        let request = decode(TUNE.as_bytes()).unwrap();
        let update = params::prepare(&request, &model, members.cipher, Some(true)).unwrap();
        (edit, update, existing)
    }
}

#[tokio::test]
async fn member_retunes_own_router() {
    let fixture = RouterFixture::new().await;
    let world = &fixture.world;
    let service = world.service();
    let aliases = BTreeMap::new();
    let view = model_context(&aliases);
    let catalog = fixture.catalog();
    let checks = admission(&view);
    let members = fixture.members(&catalog, &checks, &service.cipher);
    let request = decode(TUNE.as_bytes()).unwrap();
    let raw = decode_body(TUNE.as_bytes()).unwrap();
    let updated = service.update(&request, &raw, Some(&members)).await;
    let row = updated.unwrap().unwrap();
    let info = object_field(&row, "model_info").unwrap();
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(true)));
    assert_eq!(text_field(&row, "updated_by"), Some("actor"));
    assert_eq!(*world.events.lock().unwrap(), ["reload", "audit"]);
}

#[tokio::test]
async fn revoked_team_model_at_commit() {
    let fixture = RouterFixture::new().await;
    let world = &fixture.world;
    let service = world.service();
    let aliases = BTreeMap::new();
    let view = model_context(&aliases);
    let catalog = fixture.catalog();
    let checks = admission(&view);
    let members = fixture.members(&catalog, &checks, &service.cipher);
    let raw = decode_body(TUNE.as_bytes()).unwrap();
    let (edit, update, existing) = fixture.approved(&members, &raw).await;
    world
        .db
        .execute(r#"UPDATE "LiteLLM_TeamTable" SET models=ARRAY['original']"#)
        .await;
    let result = edit.commit(&service, "saved", &update, "actor").await;
    let error = result.unwrap_err().public().exception;
    assert_eq!(error.code, "403");
    assert_eq!(error.error_type, "team_model_access_denied");
    assert_eq!(error.param.as_deref(), Some("model"));
    let request = decode(TUNE.as_bytes()).unwrap();
    let refused = service
        .update(&request, &raw, Some(&members))
        .await
        .unwrap_err();
    assert_eq!(error, refused.public().exception);
    assert_eq!(
        dump(&service.find("saved").await.unwrap()).unwrap(),
        existing
    );
    assert!(world.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn locked_team_checks_prevent_writes() {
    let fixture = RouterFixture::new().await;
    let world = &fixture.world;
    let service = world.service();
    let aliases = BTreeMap::new();
    let view = model_context(&aliases);
    let catalog = fixture.catalog();
    let checks = admission(&view);
    let members = fixture.members(&catalog, &checks, &service.cipher);
    let raw = decode_body(TUNE.as_bytes()).unwrap();
    let (edit, update, existing) = fixture.approved(&members, &raw).await;
    world
        .db
        .execute(r#"UPDATE "LiteLLM_TeamTable" SET blocked=true"#)
        .await;
    let denied = edit
        .commit(&service, "saved", &update, "actor")
        .await
        .unwrap_err();
    assert!(matches!(denied, Failure::Slot(SlotError::Unavailable)));
    world.db.execute(r#"UPDATE "LiteLLM_TeamTable" SET blocked=false,team_member_permissions=ARRAY[]::text[]"#).await;
    let revoked = edit
        .commit(&service, "saved", &update, "actor")
        .await
        .unwrap_err();
    let refusal = revoked.public().exception;
    assert_eq!(refusal.code, "403");
    assert_eq!(refusal.error_type, "auth_error");
    assert_eq!(refusal.param.as_deref(), Some("None"));
    assert_eq!(
        dump(&service.find("saved").await.unwrap()).unwrap(),
        existing
    );
}

#[tokio::test]
async fn omitted_pricing_fields_survive_update() {
    let world = World::new().await;
    world
        .db
        .execute(
            r#"UPDATE "LiteLLM_ProxyModelTable" SET litellm_params='{
        "model":"openai/gpt-4o","tiered_pricing":[{"input_cost_per_token":0.001}],
        "output_vector_size":1536,"regional_processing_uplift_multiplier_eu":1.1,
        "regional_processing_uplift_multiplier_us":1.25,"regional_endpoint_uplift_multiplier":1.5
    }'"#,
        )
        .await;
    let service = world.service();
    let before = dump(&service.find("saved").await.unwrap()).unwrap();
    let expected = object_field(&before, "litellm_params").unwrap();
    let response = world.update(RENAME).await.unwrap().unwrap();
    let actual = object_field(&response, "litellm_params").unwrap();
    assert!(
        expected
            .iter()
            .all(|(field, value)| actual.get(field) == Some(value))
    );
    assert_eq!(
        dump(&service.find("saved").await.unwrap()).unwrap(),
        response
    );
}

#[tokio::test]
async fn stored_sibling_keeps_grants() {
    let world = World::new().await;
    world.db.execute(r#"INSERT INTO "LiteLLM_ProxyModelTable" (model_id,model_name,litellm_params,model_info,created_by,updated_by)
        VALUES ('other','original','{"model":"openai/gpt-4o"}','{"id":"other"}','owner','owner')"#).await;
    world.service().delete("saved").await.unwrap();
    let original = vec!["original".to_owned()];
    assert_eq!(world.names().await, (original.clone(), original));
    assert_eq!(
        *world.events.lock().unwrap(),
        ["catalog", "remove saved", "audit"]
    );
}

#[tokio::test]
async fn retuning_preserves_classifier_transport() {
    let world = World::new().await;
    world
        .db
        .execute(
            r#"UPDATE "LiteLLM_ProxyModelTable" SET litellm_params='{
        "model":"auto_router/complexity_router","provider_setting":"preserved",
        "api_base":null, "complexity_router_config":{"classifier_type":"jev",
        "jev_classifier_config":{"api_base":"https://example.test","api_key":"saved-key"}}}'"#,
        )
        .await;
    let tuning = r#"{"model_info":{"id":"saved"},"litellm_params":{"provider_setting":null,
       "complexity_router_config":{"classifier_type":"jev","jev_classifier_config":{"timeout":3}}}}"#;
    let row = world.update(tuning).await.unwrap().unwrap();
    let params = object_field(&row, "litellm_params").unwrap();
    assert_eq!(text_field(params, "provider_setting"), Some("preserved"));
    assert!(!params.contains_key("api_base"));
    let config = object_field(params, "complexity_router_config").unwrap();
    let classifier = object_field(config, "jev_classifier_config").unwrap();
    assert_eq!(
        text_field(classifier, "api_base"),
        Some("https://example.test")
    );
    assert_eq!(text_field(classifier, "api_key"), Some("saved-key"));
    assert!(classifier.contains_key("timeout"));
}
