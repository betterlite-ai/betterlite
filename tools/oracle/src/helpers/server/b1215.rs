use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_create::checks::{ModelWriteChecks, NoMemberRouter};
use betterlite_server_management::model_create::error::{CheckRefusal, CreateFailure};
use betterlite_server_management::model_create::request::{CreateModelRequest, decode};
use betterlite_server_management::model_create::service::{Dependencies, create_stored_model};
use betterlite_server_management::model_create::slack::NoSlackAlerts;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_management::model_team_assignment::error::ModelTeamAssignmentError;
use betterlite_server_management::model_team_assignment::types::{
    ModelTable, ModelWriter, PreparedUpdate, StoredDeployment, TeamAssignment,
};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::teams::TeamRows;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_models::store::TeamModelStore;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::runtime::Builder;
// add_new_model driven with a fake model table and a canned reload outcome: the stored row, the
// sealed credential and the reload verdict are observable without a Postgres or a serving router.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model_name: String,
    litellm_params: JsonObject,
    #[serde(default)]
    model_info: Option<JsonObject>,
    written_live: bool,
}
#[derive(Default)]
struct FakeModelTable {
    created: Mutex<Option<StoredDeployment>>,
}
#[async_trait]
impl ModelTable for FakeModelTable {
    async fn create(
        &self,
        model: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let parse = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
        let row = StoredDeployment {
            model_id: model.model_id.clone(),
            model_name: model.model_name.clone(),
            litellm_params: serde_json::from_str(&model.litellm_params).map_err(parse)?,
            model_info: serde_json::from_str(&model.model_info).map_err(parse)?,
            blocked: false,
        };
        *self.created.lock().unwrap_or_else(PoisonError::into_inner) = Some(row.clone());
        Ok(row)
    }
    async fn update(
        &self,
        _model_id: &str,
        _update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        Err(ModelTeamAssignmentError::Failure {
            message: String::from("the create path never updates"),
        })
    }
}
struct FakeReload {
    table: Arc<FakeModelTable>,
    written_live: bool,
}
#[async_trait]
impl WriteReload for FakeReload {
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        let created = self
            .table
            .created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let desired = created.iter().map(|row| row.model_id.clone()).collect();
        let live_after = if self.written_live {
            desired.clone()
        } else {
            BTreeSet::new()
        };
        ReconcileOutcome {
            still_desired: Some(desired),
            live_after: Some(live_after),
        }
    }
}
// the create path never resolves a team: the team lookup, cache and org-role ports answer absent
struct NoTeams;
#[async_trait]
impl TeamRows for NoTeams {
    async fn find_team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        Ok(None)
    }
}
#[async_trait]
impl TeamObjectCache for NoTeams {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}
#[async_trait]
impl OrgRoles for NoTeams {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}
// the B1213 checks accept the oracle params, and PTU cost attribution is disabled
struct PassPorts;
impl ModelWriteChecks for PassPorts {
    fn check(&self, _params: &JsonObject) -> Result<(), CheckRefusal> {
        Ok(())
    }
}
#[async_trait]
impl PtuAttribution for PassPorts {
    async fn enabled(&self) -> bool {
        false
    }
}
struct Fixture {
    table: Arc<FakeModelTable>,
    reload: FakeReload,
    caller: TeamCaller,
    access: TeamAccess,
    cipher: DbCipher,
}
impl Fixture {
    fn new(input: &Input) -> Self {
        let table = Arc::new(FakeModelTable::default());
        Self {
            reload: FakeReload {
                table: Arc::clone(&table),
                written_live: input.written_live,
            },
            table,
            caller: TeamCaller {
                user_id: Some(String::from("oracle-admin")),
                user_role: Some(UserRole::ProxyAdmin),
                team_id: None,
                team_service_account: false,
            },
            access: TeamAccess {
                org_roles: Arc::new(NoTeams),
            },
            cipher: DbCipher {
                settings: CipherSettings {
                    signing_key: Some(SecretString::from(String::from("model-create-oracle-key"))),
                    algorithm: Algorithm::XSalsa20Poly1305,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
        }
    }
    async fn create(
        &mut self,
        request: &CreateModelRequest,
    ) -> Result<StoredDeployment, CreateFailure> {
        let write_access = ModelWriteAccess {
            teams: &NoTeams,
            team_access: &self.access,
        };
        let assignment: TeamAssignment<'_, dyn TeamModelStore> = TeamAssignment {
            store: None,
            deployments: None,
            access: Some(&self.access),
            cache: &NoTeams,
            caller: &self.caller,
        };
        let writer = ModelWriter {
            table: self.table.as_ref(),
            slot: None,
            cipher: &self.cipher,
            new_master_key: None,
            actor: self.caller.user_id.as_deref(),
        };
        let dependencies: Dependencies<'_, NoMemberRouter, dyn TeamModelStore> = Dependencies {
            writer: Some(writer),
            store_model_in_db: true,
            access: &write_access,
            member_router: None::<&NoMemberRouter>,
            teams: assignment,
            checks: &PassPorts,
            attribution: &PassPorts,
            catalog: None,
            environment: None,
            alerting: &[],
            alerts: &NoSlackAlerts,
        };
        create_stored_model(request, &self.caller, &dependencies, &mut self.reload).await
    }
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
    let mut fixture = Fixture::new(input);
    let result = fixture.create(&request).await;
    let stored_row = fixture
        .table
        .created
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let row = result
        .as_ref()
        .ok()
        .map(|row| row_report(row, &input.litellm_params));
    let stored = stored_row
        .as_ref()
        .map(|row| row_report(row, &input.litellm_params));
    let error = result.as_ref().err().map(error_report);
    Ok(serde_json::json!({"row": row, "stored": stored, "error": error}))
}
// the FastAPI body add_new_model receives, decoded by the same request decoder the route uses
fn request_of(input: &Input) -> Result<CreateModelRequest, Box<HelperError>> {
    let body = serde_json::json!({
        "model_name": input.model_name,
        "litellm_params": input.litellm_params,
        "model_info": input.model_info,
    });
    let bytes =
        serde_json::to_vec(&body).map_err(|error| helper_failure("Request", error.to_string()))?;
    decode(&bytes).map_err(|issue| {
        helper_failure("Request", serde_json::to_string(&issue).unwrap_or_default())
    })
}
fn row_report(row: &StoredDeployment, sent: &JsonObject) -> serde_json::Value {
    let mut model_info = row.model_info.clone();
    model_info.retain(|key, _| key != "id");
    let api_key_encrypted = text_value(sent, "api_key")
        .map(|key| text_value(&row.litellm_params, "api_key").is_some_and(|stored| stored != key));
    serde_json::json!({
        "model_name": row.model_name,
        "model_info": Json::Object(model_info),
        "api_key_encrypted": api_key_encrypted,
    })
}
fn text_value<'object>(object: &'object JsonObject, name: &str) -> Option<&'object str> {
    match object.get(name) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
fn error_report(failure: &CreateFailure) -> serde_json::Value {
    serde_json::json!({
        "type": failure.exception.error_type,
        "param": failure.exception.param,
        "code": failure.exception.code,
        "saved_to_database": failure.exception.message.contains("was saved to the database"),
        "not_live": failure.exception.message.contains("are not live in this pod's router"),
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
