mod effects;
mod policy;
mod report;
mod rows;
mod sources;
mod store;
mod teams;

use betterlite_auth::user_roles::UserRole;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::model_patch::request::{PatchRequest, decode};
use betterlite_server_management::model_patch::service::{Dependencies, patch_stored_model};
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
struct Input {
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

async fn answer(input: &Input) -> HelperResult {
    let request = request_of(input)?;
    let seed = input.stored.as_ref().map(stored_row);
    let connected = match input.database {
        Database::Connected => true,
        Database::Disconnected => false,
    };
    let storage = match input.storage {
        Storage::Enabled => true,
        Storage::Disabled => false,
    };
    let store = FakeStore::new(connected, seed.clone(), input.failure);
    let policy = FakePolicy {
        denial: input.denial,
    };
    let rename = FakeRename::default();
    let audit = FakeAudit::default();
    let mut reload = FakeReload::new(input.reload);
    let caller = caller_of(input);
    let team_access = access();
    let teams = FakeTeams::new(input.member)?;
    let team_store = FakeTeamStore;
    let cache = FakeCache;
    let assignment: TeamAssignment<'_, dyn TeamModelStore + '_> = TeamAssignment {
        store: Some(&team_store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    let model_write = ModelWriteAccess {
        teams: &teams,
        team_access: &team_access,
    };
    let codec = cipher();
    let live = NoLive;
    let loaded = NoCatalog;
    let attribution = Flag { enabled: false };
    let sources = PatchSources {
        cipher: &codec,
        live: &live,
        loaded: &loaded,
        attribution: &attribution,
    };
    let router = GrantingRouter;
    let now = fixed_now()?;
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: storage,
        config_model_ids: &input.config_model_ids,
        teams: assignment,
        model_write: &model_write,
        sources,
        policy: &policy,
        member_router: Some(&router),
        rename: &rename,
        audit: &audit,
        catalog: None,
        environment: None,
        now,
    };
    let result = patch_stored_model(MODEL_ID, &request, &caller, &dependencies, &mut reload).await;
    let report = Report {
        row: store.row().as_ref().map(|written| {
            row_report(
                written,
                input
                    .stored
                    .as_ref()
                    .map(|row_input| &row_input.litellm_params),
            )
        }),
        stored: seed.as_ref().map(|row| {
            row_report(
                row,
                input
                    .stored
                    .as_ref()
                    .map(|row_input| &row_input.litellm_params),
            )
        }),
        error: result.as_ref().err().map(error_report),
        rename: rename.calls(),
        audit: audit_report(audit.entry().as_ref()),
        reload_calls: reload.calls,
    };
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
