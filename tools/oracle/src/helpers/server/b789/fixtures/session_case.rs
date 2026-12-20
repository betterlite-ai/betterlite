use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::password_policy::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::password_policy::error::{ERROR_TYPE, PARAM, STATUS};
use betterlite_server_management::proxy_request_contracts::user::{
    ChangePasswordRequest, ChangePasswordResponse,
};
use betterlite_server_management::ui_sessions::change::{ChangePasswordDeps, change_password};
use betterlite_server_management::ui_sessions::error::UiSessionError;
use betterlite_server_management::ui_sessions::logout::{Logout, clear_session_cookie, logout};
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, SessionEviction, UiSessionAudit,
    UiSessionRows, UserPasswords,
};
use betterlite_server_management::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::runtime::Builder;

use super::state::{Failure, Screening, SessionSeed, World};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    // The request clock the case pins, so LiteLLM's expiry and betterlite's render the same instant.
    pub(crate) now: i64,
    pub(crate) sessions: Vec<SessionSeed>,
    pub(crate) steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Caller {
    pub(crate) user_id: Option<String>,
    pub(crate) team_id: Option<String>,
    pub(crate) token: Option<String>,
    pub(crate) metadata: Option<Value>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Function {
    ChangePassword,
    Revoke,
    Logout,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    pub(crate) function: Function,
    pub(crate) database: bool,
    pub(crate) caller: Caller,
    pub(crate) current_password: String,
    pub(crate) new_password: String,
    pub(crate) stored_password: Option<String>,
    pub(crate) general_settings: Map<String, Value>,
    pub(crate) breached: bool,
    pub(crate) keep_hashed_token: Option<String>,
    pub(crate) changed_by: Option<String>,
    pub(crate) failures: Vec<Failure>,
}

pub(crate) fn execute(input: &Input) -> HelperResult {
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_steps(input))
}

async fn run_steps(input: &Input) -> HelperResult {
    let world = World::new(&input.sessions)?;
    let at = DateTime::from_timestamp(input.now, 0)
        .ok_or("the case clock is out of range")
        .or_value_error()?;
    let mut answers = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        answers.push(run_step(&world, step, at).await?);
    }
    Ok(json!({"answers": answers, "effects": world.effects()}))
}

async fn run_step(world: &World, step: &Step, at: DateTime<Utc>) -> HelperResult {
    match step.function {
        Function::ChangePassword => change_step(world, step).await,
        Function::Revoke => session_step(world, step, SessionAction::Revoke).await,
        Function::Logout => session_step(world, step, SessionAction::Logout { at }).await,
    }
}

#[derive(Clone, Copy)]
enum SessionAction {
    Revoke,
    Logout { at: DateTime<Utc> },
}

async fn change_step(world: &World, step: &Step) -> HelperResult {
    let settings = settings(&step.general_settings)?;
    world.seed_password(step.stored_password.as_deref());
    world.configure(
        &step.failures,
        Screening {
            breached: step.breached,
            enabled: settings.check_breached_passwords,
        },
    );
    let caller = caller_auth(&step.caller)?;
    let request = ChangePasswordRequest {
        current_password: SecretString::from(step.current_password.clone()),
        new_password: SecretString::from(step.new_password.clone()),
    };
    let passwords: Option<&dyn UserPasswords> = step.database.then_some(world);
    let hasher: &dyn PasswordHashing = world;
    let breach: &dyn BreachScreening = world;
    let audit: &dyn UiSessionAudit = world;
    let deps = ChangePasswordDeps {
        passwords,
        revocation: revocation_for(world, step),
        hasher,
        policy: &settings,
        breach,
        audit: Some(audit),
    };
    let outcome = change_password(&deps, &caller, &request).await;
    Ok(change_answer(outcome))
}

fn revocation_for<'world>(world: &'world World, step: &Step) -> Revocation<'world> {
    let sessions: Option<&dyn UiSessionRows> = step.database.then_some(world);
    let archive: Option<&dyn SessionArchive> = step.database.then_some(world);
    let eviction: Option<&dyn SessionEviction> = step.database.then_some(world);
    Revocation {
        sessions,
        archive,
        eviction,
    }
}

async fn session_step(world: &World, step: &Step, action: SessionAction) -> HelperResult {
    world.configure(
        &step.failures,
        Screening {
            breached: false,
            enabled: false,
        },
    );
    let caller = caller_auth(&step.caller)?;
    let revocation = revocation_for(world, step);
    match action {
        SessionAction::Revoke => {
            let revoked = revoke_ui_session_keys(
                &revocation,
                &caller,
                step.caller.user_id.as_deref().unwrap_or_default(),
                step.keep_hashed_token.as_deref(),
                step.changed_by.as_deref(),
            )
            .await;
            Ok(json!({"function": "revoke", "revoked": revoked}))
        }
        SessionAction::Logout { at } => {
            let closing = Logout {
                sessions: revocation.sessions,
                archive: revocation.archive,
                eviction: revocation.eviction,
            };
            match logout(&closing, &caller).await {
                Ok(outcome) => Ok(json!({
                    "function": "logout",
                    "status": 200_i32,
                    "body": {"message": outcome.message},
                    "set_cookie": clear_session_cookie(at),
                })),
                Err(error) => Ok(error_answer("logout", &error)),
            }
        }
    }
}

fn change_answer(outcome: Result<ChangePasswordResponse, UiSessionError>) -> Value {
    match outcome {
        Ok(answer) => json!({
            "function": "change_password",
            "status": 200_i32,
            "body": {"user_id": answer.user_id, "message": answer.message},
        }),
        Err(error) => error_answer("change_password", &error),
    }
}

fn error_answer(function: &str, error: &UiSessionError) -> Value {
    let status = error.status_code();
    let body = if let UiSessionError::Password(failure) = error {
        json!({"error": {
            "message": failure.to_string(),
            "type": ERROR_TYPE,
            "param": PARAM,
            "code": STATUS.to_string(),
        }})
    } else if let Some(detail) = error.detail_error() {
        json!({"detail": {"error": detail}})
    } else {
        json!({"error": {
            "message": "Internal server error",
            "type": "internal_server_error",
        }})
    };
    json!({"function": function, "status": status, "body": body})
}

fn caller_auth(caller: &Caller) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let fields = json!({
        "user_id": &caller.user_id,
        "team_id": &caller.team_id,
        "token": &caller.token,
        "metadata": &caller.metadata,
    });
    let mut dict: BTreeMap<String, JsonData> = serde_json::from_value(fields)?;
    // UserAPIKeyAuth.model_construct leaves a null metadata as None; the typed model reads null as absent.
    dict.retain(|_, value| !matches!(value, JsonData::Null));
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(dict)).or_config_error()?;
    Ok(auth)
}

fn settings(general: &Map<String, Value>) -> Result<Settings, Box<HelperError>> {
    let source = json!({"general_settings": general}).to_string();
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .or_config_error()?;
    Ok(loaded.sections.password_policy)
}
