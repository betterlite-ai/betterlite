use super::user_defaults::DefaultInternalUserParams;
use super::{
    decode::{SignupDefaults, SignupKind, decode_signup_defaults},
    error::SignupError,
    record::record,
    references::validate_teams,
    state::SignupState,
};
use crate::config_overlay_port::ConfigOverlayPort;
use crate::settings_services::{
    config::settings_block,
    error::SettingsUpdateError,
    projection::settings_with_schema,
    response::{SettingsResponse, SettingsUpdateResponse},
    service::{SettingsUpdate, SettingsUpdatePorts, update_litellm_setting},
};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_server_base::caller_identity::audit_identity;
use betterlite_server_management::proxy_request_contracts::user::NewUserTeams;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

pub async fn get_defaults(
    overlay: &dyn ConfigOverlayPort,
    kind: SignupKind,
) -> Result<SettingsResponse, SignupError> {
    let config = overlay
        .reload_config()
        .await
        .map_err(SettingsUpdateError::from)?;
    let values = settings_block(&config.values, kind.setting().as_str())
        .map_err(SettingsUpdateError::from)?;
    let defaults = decode_signup_defaults(&serde_json::to_vec(&values)?, kind)?;
    Ok(settings_with_schema(&record(&defaults)?))
}

pub async fn patch_defaults(
    state: &SignupState,
    overlay: &dyn ConfigOverlayPort,
    caller: &Principal,
    defaults: &SignupDefaults,
) -> Result<SettingsUpdateResponse, SignupError> {
    let kind = validate(state, caller, defaults).await?;
    let record = record(defaults)?;
    let identity = audit_identity(caller)?;
    let update = SettingsUpdate {
        record: &record,
        setting: kind.setting(),
        success_message: kind.message(),
        admin: &identity,
    };
    let ports = SettingsUpdatePorts {
        overlay,
        database: state.database.as_deref(),
        runtime: state.runtime.as_ref(),
        audit: state.audit.as_ref(),
    };
    // Each save diffs its reloaded baseline; keep config-file ownership without holding a lock across I/O.
    let current = &state.config;
    let mut snapshot = ProxyConfigState {
        general_settings: current.general_settings.clone(),
        router_settings: current.router_settings.clone(),
        litellm_settings: current.litellm_settings.clone(),
        environment_variables: current.environment_variables.clone(),
        config_file_path: current.config_file_path.clone(),
        store_model_in_db: current.store_model_in_db,
        snapshot: current.snapshot.clone(),
    };
    Ok(update_litellm_setting(ports, &mut snapshot, &update).await?)
}

async fn validate(
    state: &SignupState,
    caller: &Principal,
    defaults: &SignupDefaults,
) -> Result<SignupKind, SignupError> {
    match defaults {
        SignupDefaults::User(user) => {
            validate_user(state, caller, user).await?;
            Ok(SignupKind::User)
        }
        SignupDefaults::Team(team) => {
            if let Some(id) = &team.organization_id {
                let database = state.references.as_deref().ok_or(SignupError::NoDatabase)?;
                if !database.organization_exists(id).await? {
                    return Err(SignupError::Reference(format!(
                        "Organization not found: {id}. An organization must exist before it can be set as the default organization for new teams."
                    )));
                }
            }
            Ok(SignupKind::Team)
        }
    }
}

async fn validate_user(
    state: &SignupState,
    caller: &Principal,
    user: &DefaultInternalUserParams,
) -> Result<(), SignupError> {
    if let Some(teams) = &user.teams {
        let ids = match teams {
            NewUserTeams::Ids(ids) => ids.clone(),
            NewUserTeams::Records(records) => {
                records.iter().map(|team| team.team_id.clone()).collect()
            }
        };
        validate_teams(&ids, state.references.as_deref()).await?;
        if let NewUserTeams::Records(records) = teams {
            for team in records {
                if let Err(error) = state.budgets.update(team, caller).await {
                    tracing::info!(team_id = %team.team_id, error = error.message(), "could not update default team member budget; continuing");
                }
            }
        }
    }

    Ok(())
}
