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
use betterlite_server_management::ui_sessions::logout::{Logout, logout};
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, SessionEviction, UiSessionAudit,
    UiSessionRows, UserPasswords,
};
use betterlite_server_management::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::runtime::Builder;

use super::state::{Failure, SessionSeed, World};

// Starlette's delete_cookie("token") defaults, as the logout route renders them.
const CLEAR_SESSION_COOKIE: &str =
    "token=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; SameSite=lax";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub sessions: Vec<SessionSeed>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub token: Option<String>,
    pub metadata: Option<Value>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Function {
    ChangePassword,
    Revoke,
    Logout,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub function: Function,
    pub database: bool,
    pub caller: Caller,
    pub current_password: String,
    pub new_password: String,
    pub stored_password: Option<String>,
    pub general_settings: Map<String, Value>,
    pub breached: bool,
    pub keep_hashed_token: Option<String>,
    pub changed_by: Option<String>,
    pub failures: Vec<Failure>,
}

pub fn execute(input: &Input) -> HelperResult {
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_steps(input))
}

async fn run_steps(input: &Input) -> HelperResult {
    let world = World::new(&input.sessions)?;
    let mut answers = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        answers.push(run_step(&world, step).await?);
    }
    Ok(json!({"answers": answers, "effects": world.effects()}))
}

async fn run_step(world: &World, step: &Step) -> HelperResult {
    match step.function {
        Function::ChangePassword => change_step(world, step).await,
        Function::Revoke => revoke_step(world, step).await,
        Function::Logout => logout_step(world, step).await,
    }
}

async fn change_step(world: &World, step: &Step) -> HelperResult {
    let settings = settings(&step.general_settings)?;
    world.seed_password(step.stored_password.as_deref());
    world.configure(
        &step.failures,
        step.breached,
        settings.check_breached_passwords,
    );
    let caller = caller_auth(&step.caller)?;
    let request = ChangePasswordRequest {
        current_password: SecretString::from(step.current_password.clone()),
        new_password: SecretString::from(step.new_password.clone()),
    };
    let passwords: Option<&dyn UserPasswords> = if step.database { Some(world) } else { None };
    let sessions: Option<&dyn UiSessionRows> = if step.database { Some(world) } else { None };
    let archive: Option<&dyn SessionArchive> = if step.database { Some(world) } else { None };
    let eviction: Option<&dyn SessionEviction> = if step.database { Some(world) } else { None };
    let hasher: &dyn PasswordHashing = world;
    let breach: &dyn BreachScreening = world;
    let audit: &dyn UiSessionAudit = world;
    let deps = ChangePasswordDeps {
        passwords,
        revocation: Revocation {
            sessions,
            archive,
            eviction,
        },
        hasher,
        policy: &settings,
        breach,
        audit: Some(audit),
    };
    let outcome = change_password(&deps, &caller, &request).await;
    Ok(change_answer(outcome))
}

async fn revoke_step(world: &World, step: &Step) -> HelperResult {
    world.configure(&step.failures, false, false);
    let caller = caller_auth(&step.caller)?;
    let user_id = step.caller.user_id.as_deref().unwrap_or_default();
    let sessions: Option<&dyn UiSessionRows> = if step.database { Some(world) } else { None };
    let archive: Option<&dyn SessionArchive> = if step.database { Some(world) } else { None };
    let eviction: Option<&dyn SessionEviction> = if step.database { Some(world) } else { None };
    let revocation = Revocation {
        sessions,
        archive,
        eviction,
    };
    let revoked = revoke_ui_session_keys(
        &revocation,
        &caller,
        user_id,
        step.keep_hashed_token.as_deref(),
        step.changed_by.as_deref(),
    )
    .await;
    Ok(json!({"function": "revoke", "revoked": revoked}))
}

async fn logout_step(world: &World, step: &Step) -> HelperResult {
    world.configure(&step.failures, false, false);
    let caller = caller_auth(&step.caller)?;
    let sessions: Option<&dyn UiSessionRows> = if step.database { Some(world) } else { None };
    let archive: Option<&dyn SessionArchive> = if step.database { Some(world) } else { None };
    let eviction: Option<&dyn SessionEviction> = if step.database { Some(world) } else { None };
    let closing = Logout {
        sessions,
        archive,
        eviction,
    };
    match logout(&closing, &caller).await {
        Ok(outcome) => Ok(json!({
            "function": "logout",
            "status": 200,
            "body": {"message": outcome.message},
            "set_cookie": CLEAR_SESSION_COOKIE,
        })),
        Err(error) => Ok(error_answer("logout", &error)),
    }
}

fn change_answer(outcome: Result<ChangePasswordResponse, UiSessionError>) -> Value {
    match outcome {
        Ok(answer) => json!({
            "function": "change_password",
            "status": 200,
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
    let dict: BTreeMap<String, JsonData> = serde_json::from_value(fields)?;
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
