mod runtime;

use self::runtime::PendingUpdate;

use super::{observed::ResponseMode, policy::Grants, ports::Recording};
use crate::key_create_caller::CreateCaller;
use crate::key_patch_fields::{
    Row,
    fixtures::database::{SeedKey, TestDatabase},
};
use crate::key_patch_policy::deps::PatchDeps;
use crate::key_policy_fields::hooks::KeyHooks;
use crate::key_update_write::error::UpdateError;
use crate::management_effects::fixtures::auth_cache::memory_auth_cache;
use crate::team_fields::rows::GeneralSettingsMap;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::{backend::memory::local::LocalMemoryOps, dual_cache::DualCache};
use betterlite_config::sections::{
    budget_reset::BudgetResetSettings, key_limit_policy::UpperboundKeyGenerateParams,
};
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::key_fields::{decode::TypedValue, update::UpdateKeyRequest};
use chrono::Utc;
use futures_util::future::LocalBoxFuture;
use jiff::tz::TimeZoneDatabase;
use std::collections::BTreeMap;
use std::sync::Arc;

const SETTINGS: GeneralSettingsMap = GeneralSettingsMap {
    entries: BTreeMap::new(),
};

type Presence = bool;
type MemoryAuth = AuthCache<DualCache<LocalMemoryOps>>;

pub(crate) struct Harness {
    pub(crate) database: TestDatabase,
    pub(crate) recording: Arc<Recording>,
    pub(crate) cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub(crate) hooks: KeyHooks,
    pub(crate) existing: Option<LiteLLMVerificationToken>,
    pub(crate) db_present: Presence,
    pub(crate) router: bool,
    pub(crate) missing_team: bool,
    pub(crate) team: JsonData,
    pub(crate) role: &'static str,
    pub(crate) upperbound: Option<UpperboundKeyGenerateParams>,
    pub(crate) mode: ResponseMode,
    pub(crate) servers: Vec<MCPServer>,
}

impl Harness {
    pub(crate) async fn new() -> Self {
        let database = TestDatabase::start().await;
        let connection = database.prisma().writer.session().await.unwrap();
        connection.batch_execute(r#"
            ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN access_group_ids TEXT[], ADD COLUMN policies TEXT[], ADD COLUMN organization_id TEXT, ADD COLUMN max_budget DOUBLE PRECISION, ADD COLUMN rpm_limit BIGINT, ADD COLUMN tpm_limit BIGINT, ADD COLUMN user_id TEXT;
            CREATE TABLE "LiteLLM_MCPServerTable" (server_id TEXT, alias TEXT, server_name TEXT);
            CREATE TABLE "LiteLLM_AccessGroupTable" (access_group_id TEXT PRIMARY KEY, assigned_key_ids TEXT[] DEFAULT '{}');
            INSERT INTO "LiteLLM_AccessGroupTable" (access_group_id) VALUES ('g1'), ('g2');
        "#).await.unwrap();
        database
            .seed_key(SeedKey {
                token: "stored-hash",
                key_alias: Some("before"),
                metadata: "{}",
                budget_id: None,
                team_id: None,
            })
            .await;
        Self {
            database,
            recording: Arc::new(Recording::default()),
            cache: Arc::new(memory_auth_cache().unwrap()),
            hooks: KeyHooks::default(),
            existing: Some(
                serde_json::from_str(r#"{"token":"stored-hash","key_alias":"before"}"#).unwrap(),
            ),
            db_present: true,
            router: true,
            missing_team: false,
            team: serde_json::from_str(r#"{"team_id":"new","tpm_limit":10,"rpm_limit":5}"#)
                .unwrap(),
            role: "proxy_admin",
            upperbound: None,
            mode: ResponseMode::Normal,
            servers: Vec::new(),
        }
    }

    pub(crate) fn run<'request>(
        &'request self,
        document: &'request str,
    ) -> LocalBoxFuture<'request, Result<Row, UpdateError>> {
        Box::pin(async move {
            let data = UpdateKeyRequest::read(&TypedValue {
                json: serde_json::from_str(document).unwrap(),
            })
            .unwrap();
            let (auth, caller, principal) = self.identity();
            let now = Utc::now();
            let reset = BudgetResetSettings::default();
            let timezones = TimeZoneDatabase::from_env();
            let deps = PatchDeps {
                caller: &caller,
                auth: &auth,
                principal: &principal,
                client: self.db_present.then(|| self.database.prisma()),
                checks: &Grants,
                grants: &Grants,
                settings: &SETTINGS,
                reset: &reset,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
                timezones: &timezones,
                llm_router_present: self.router,
            };
            let pending = PendingUpdate {
                harness: self,
                data: &data,
                deps: &deps,
            };
            Box::pin(pending.run_teams()).await
        })
    }

    fn identity(&self) -> (UserAPIKeyAuth, CreateCaller, Principal) {
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
            String::from("user_role"),
            JsonData::String(self.role.to_owned()),
        )])))
        .unwrap();
        let mut caller = CreateCaller::from_auth(&auth).unwrap();
        caller.user_id = Some(String::from("actor"));
        let principal = principal_from_key(
            &auth,
            Projection {
                auth_method: AuthMethod::ApiKey,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        );
        (auth, caller, principal)
    }
}
