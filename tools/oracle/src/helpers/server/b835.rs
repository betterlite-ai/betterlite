mod effects;
mod policy;
mod report;
mod rows;
mod sources;
mod store;
mod teams;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::model_patch::error::PatchFailure;
use betterlite_server_management::model_patch::request::{PatchRequest, decode};
use betterlite_server_management::model_patch::service::{Dependencies, patch_stored_model};
use betterlite_server_management::model_patch::store::StoredRow;
use betterlite_server_management::model_team_assignment::types::{PatchSources, TeamAssignment};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::team_models::store::TeamModelStore;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tokio::runtime::Builder;

use effects::{FakeAudit, FakeReload, FakeRename};
use policy::FakePolicy;
use report::{Report, audit_report, error_report, row_report};
use rows::{cipher, stored_row};
use sources::{Flag, GrantingRouter, NoCatalog, NoLive};
use store::FakeStore;
use teams::{FakeCache, FakeTeamStore, FakeTeams, access};

const MODEL_ID: &str = "m-1";
// updated_at is not part of the report, so any fixed instant matches the proxy's row
const NOW_SECONDS: i64 = 1_704_164_645;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredInput {
    model_name: String,
    litellm_params: JsonObject,
    model_info: JsonObject,
    blocked: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    #[serde(default)]
    stored: Option<StoredInput>,
    patch: JsonObject,
    user_id: Option<String>,
    user_role: Role,
    database: Database,
    storage: Storage,
    config_model_ids: Vec<String>,
    member: bool,
    denial: Denial,
    reload: ReloadKind,
    failure: StoreFailure,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Admin,
    User,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Database {
    Connected,
    Disconnected,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Storage {
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Denial {
    Allowed,
    Unauthorized,
    CredentialMissing,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReloadKind {
    Live,
    Missing,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoreFailure {
    None,
    Read,
    Write,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| helper_failure("RuntimeError", error.to_string()))?;
        runtime.block_on(answer(input))
    }
}

// The fakes patch_stored_model reads beside the request and caller.
struct World {
    store: FakeStore,
    seed: Option<StoredRow>,
    policy: FakePolicy,
    rename: FakeRename,
    audit: FakeAudit,
    teams: FakeTeams,
    team_store: FakeTeamStore,
    team_access: TeamAccess,
    cache: FakeCache,
    codec: DbCipher,
    live: NoLive,
    loaded: NoCatalog,
    attribution: Flag,
    router: GrantingRouter,
    config_model_ids: Vec<String>,
    storage: bool,
    now: DateTime<Utc>,
}

impl World {
    fn new(input: &Input) -> Result<Self, Box<HelperError>> {
        let storage = matches!(input.storage, Storage::Enabled);
        let connected = matches!(input.database, Database::Connected);
        let seed = input.stored.as_ref().map(stored_row);
        Ok(Self {
            store: FakeStore::new(connected, seed.clone(), input.failure),
            seed,
            policy: FakePolicy {
                denial: input.denial,
            },
            rename: FakeRename::default(),
            audit: FakeAudit::default(),
            teams: FakeTeams::new(input.member)?,
            team_store: FakeTeamStore,
            team_access: access(),
            cache: FakeCache,
            codec: cipher(),
            live: NoLive,
            loaded: NoCatalog,
            attribution: Flag { enabled: false },
            router: GrantingRouter,
            config_model_ids: input.config_model_ids.clone(),
            storage,
            now: fixed_now()?,
        })
    }

    fn dependencies<'world>(
        &'world self,
        caller: &'world TeamCaller,
        model_write: &'world ModelWriteAccess<'_>,
    ) -> Dependencies<'world, GrantingRouter> {
        let teams: TeamAssignment<'world, dyn TeamModelStore + 'world> = TeamAssignment {
            store: Some(&self.team_store),
            deployments: None,
            access: Some(&self.team_access),
            cache: &self.cache,
            caller,
        };
        Dependencies {
            store: &self.store,
            store_model_in_db: self.storage,
            general_settings: None,
            config_model_ids: &self.config_model_ids,
            teams,
            model_write,
            sources: PatchSources {
                cipher: &self.codec,
                live: &self.live,
                loaded: &self.loaded,
                attribution: &self.attribution,
            },
            policy: &self.policy,
            member_router: Some(&self.router),
            rename: &self.rename,
            audit: &self.audit,
            catalog: None,
            environment: None,
            now: self.now,
        }
    }

    fn report(&self, input: &Input, failure: Option<&PatchFailure>, reload_calls: u32) -> Report {
        let stored_params = input.stored.as_ref().map(|row| &row.litellm_params);
        Report {
            row: self
                .store
                .row()
                .as_ref()
                .map(|written| row_report(written, stored_params)),
            stored: self.seed.as_ref().map(|row| row_report(row, stored_params)),
            error: failure.map(error_report),
            rename: self.rename.calls(),
            audit: audit_report(self.audit.entry().as_ref()),
            reload_calls,
        }
    }
}

async fn answer(input: &Input) -> HelperResult {
    let request = request_of(input)?;
    let caller = caller_of(input);
    let world = World::new(input)?;
    let write_access = ModelWriteAccess {
        teams: &world.teams,
        team_access: &world.team_access,
    };
    let dependencies = world.dependencies(&caller, &write_access);
    let mut reload = FakeReload::new(input.reload);
    let result = patch_stored_model(MODEL_ID, &request, &caller, &dependencies, &mut reload).await;
    let report = world.report(input, result.as_ref().err(), reload.calls);
    serde_json::to_value(report).map_err(|error| helper_failure("Output", error.to_string()))
}

fn caller_of(input: &Input) -> TeamCaller {
    let role = match input.user_role {
        Role::Admin => Some(UserRole::ProxyAdmin),
        Role::User => None,
    };
    TeamCaller {
        user_id: input.user_id.clone(),
        user_role: role,
        team_id: None,
        team_service_account: false,
    }
}

fn fixed_now() -> Result<DateTime<Utc>, Box<HelperError>> {
    DateTime::from_timestamp(NOW_SECONDS, 0).ok_or_else(|| {
        helper_failure(
            "RuntimeError",
            String::from("the fixed clock is outside the supported range"),
        )
    })
}

fn request_of(input: &Input) -> Result<PatchRequest, Box<HelperError>> {
    let body = serde_json::to_vec(&input.patch)
        .map_err(|error| helper_failure("Request", error.to_string()))?;
    decode(&body).map_err(|issue| {
        helper_failure("Request", serde_json::to_string(&issue).unwrap_or_default())
    })
}

fn helper_failure(class: &str, message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
