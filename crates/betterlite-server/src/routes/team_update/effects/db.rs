use crate::routing::router_weights;
use crate::state::ServerState;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_repository::decoder::decode_team_record;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamQueryError, TeamRepository};
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_models::decisions::Json;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::router_weight_references::settings::validate_settings_weights;
use betterlite_server_management::team_fields::metadata::{
    MetadataRequest, TeamMetadataOperation, TeamMetadataRequester,
};
use betterlite_server_management::team_fields::validation::{
    TeamMetadataValidatorRegistry,
    // ast-grep-ignore: no-long-names
    validate_team_metadata_if_configured,
};
use betterlite_server_management::team_update::effects::MetadataValidation;
use betterlite_server_management::team_update::error::TeamUpdateError;

// The team read every later effect works from.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn find_team(
    store: Option<&Arc<PostgresStore>>,
    team_id: &str,
) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
    let Some(database) = store else {
        return Ok(None);
    };
    let repository = TeamRepository {
        database: TeamDatabase {
            db: database.as_ref(),
            writer_db: database.as_ref(),
        },
        use_writer: true,
    };
    let record = repository
        .table()
        .find_unique(team_id)
        .await
        .map_err(TeamUpdateError::from)?;
    decode_team_record(record.as_ref())
        .map_err(|source| TeamUpdateError::from(TeamQueryError::from(source)))
}

// The organization outranks the roster, so the server's own lookup answers with its strongest role.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn strongest_role(
    access: Option<&TeamAccess>,
    caller: &TeamCaller,
    team: &TeamBase<String>,
) -> Result<Option<TeamRole>, TeamUpdateError> {
    let Some(team_access) = access else {
        return Ok(None);
    };
    team_access
        .strongest_role(caller, team)
        .await
        .map_err(TeamUpdateError::from)
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn destination_org_admin(
    access: Option<&TeamAccess>,
    user_id: &str,
    organization_id: &str,
) -> Result<bool, TeamUpdateError> {
    let Some(team_access) = access else {
        return Ok(false);
    };
    team_access
        .org_roles
        .is_org_admin(user_id, organization_id)
        .await
        .map_err(TeamUpdateError::from)
}

// validate_router_settings_weights: the stored deployment rows the weights name, read through the server's model table.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn validate_router_weights(
    store: Option<&Arc<PostgresStore>>,
    team_id: &str,
    router_settings: &BTreeMap<String, JsonData>,
    server: &ServerState,
) -> Result<(), TeamUpdateError> {
    let Some(database) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let text = serde_json::to_string(router_settings)
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    let settings: Json =
        serde_json::from_str(&text).map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    let availability = Availability::default();
    let models = ModelRepository::new(
        Some(prisma(database.as_ref(), &availability)),
        redis_config_change_publisher::<TableError>(None),
        None,
        db_cipher(&server.config.general_settings.cipher),
    );
    let set = router_weights::deployments(server)
        .inspect_err(|error| tracing::warn!(%error, "cannot index team deployments"))
        .ok();
    let catalog = set.as_ref().map(|view| &view.catalog);
    validate_settings_weights(Some(&settings), Some(team_id), Some(&models), catalog)
        .await
        .map_err(TeamUpdateError::from)
}

// The proxy has no validator registry wired to the route yet, so an unconfigured proxy validates nothing.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn validate_metadata(
    request: MetadataValidation<'_>,
) -> Result<(), TeamUpdateError> {
    let validators = TeamMetadataValidatorRegistry::default();
    let metadata = MetadataRequest {
        operation: TeamMetadataOperation::Update,
        metadata: request.metadata,
        existing_metadata: request.existing_metadata,
        team_id: Some(request.team_id),
        team_alias: request.team_alias,
        requester: TeamMetadataRequester {
            user_id: request.user_id.map(str::to_owned),
            user_email: request.user_email.map(str::to_owned),
            user_role: request.user_role.map(str::to_owned),
        },
    };
    // ast-grep-ignore: no-long-names
    validate_team_metadata_if_configured(metadata, &validators, request.settings)
        .await
        .map_err(TeamUpdateError::from)
}

// _encrypt_callback_vars: every logging entry's callback_vars is sealed with the server's cipher.
#[cfg_attr(test, mutants::skip)]
pub(super) fn encrypt_callback_vars(
    settings: &CipherSettings,
    metadata: &mut JsonData,
) -> Result<(), TeamUpdateError> {
    let payload = serde_json::to_value(&*metadata)
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    let cipher = db_cipher(settings);
    let transformed = transform_callback_vars(&payload, &Transform::Encrypt(&cipher));
    *metadata = serde_json::from_value(transformed)
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    Ok(())
}

// B700's StoredCipher over the server's cipher settings; the table repositories take it by value and it is not Clone.
#[cfg_attr(test, mutants::skip)]
fn db_cipher(settings: &CipherSettings) -> DbCipher {
    StoredCipher {
        settings: settings.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

#[cfg_attr(test, mutants::skip)]
const fn prisma<'store>(
    store: &'store PostgresStore,
    availability: &'store Availability,
) -> PrismaClient<'store> {
    PrismaClient {
        writer: store,
        reader: store,
        availability,
    }
}
