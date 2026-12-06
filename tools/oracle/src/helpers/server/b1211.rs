use std::sync::Arc;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::CALLBACK_VAR_ENCRYPTED_PREFIX;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::team_callback_policy::audit::TeamCallbackAudit;
use betterlite_server_management::team_logging_controls::caller::LoggingCaller;
use betterlite_server_management::team_logging_controls::disable::{
    DisableCall, DisableDeps, DisableResponse, disable_team_logging,
};
use betterlite_server_management::team_logging_controls::error::{
    TeamLoggingError, TeamLoggingFailure,
};
use betterlite_server_management::team_logging_controls::read::{
    CallbackResponse, ReadCall, ReadDeps, get_team_callbacks,
};
use betterlite_server_management::team_logging_controls::store::TeamLoggingStore;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::{Builder, Runtime};

use fakes::{CaseCache, CaseOrgRoles, CaseStore, case_audit, case_cipher, case_team};

mod fakes;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    function: Function,
    team_id: String,
    caller: Caller,
    team: Option<TeamCase>,
    database: bool,
    find_failure: Option<Failure>,
    update_failure: Option<Failure>,
    update_missing: bool,
    changed_by: Option<String>,
    stored_encrypted: bool,
    org_admin: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    Disable,
    Get,
}

// the failure the fake store raises, matching the exception the LiteLLM helper's fake raises
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Http,
    Proxy,
    Runtime,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    user_id: Option<String>,
    user_role: Option<UserRole>,
    api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamCase {
    team_id: String,
    organization_id: Option<String>,
    metadata: Json,
    members_with_roles: Vec<MemberCase>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberCase {
    user_id: Option<String>,
    user_email: Option<String>,
    role: MemberRole,
}

#[derive(Debug, Serialize)]
struct StepResult {
    value: Value,
    error: Option<ErrorOut>,
    written: Option<Value>,
    written_encrypted: bool,
    wrote: bool,
    refreshed: bool,
}

// the normalized exception: an HTTPException body, or the ProxyException envelope LiteLLM re-raises
#[derive(Debug, Serialize)]
struct ErrorOut {
    kind: &'static str,
    status: Option<u16>,
    detail: Value,
    message: Option<String>,
    error_type: Option<String>,
    param: Option<String>,
    code: Option<String>,
}

enum Outcome {
    Disable(Result<DisableResponse, TeamLoggingError>),
    Get(Result<CallbackResponse, TeamLoggingError>),
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let cipher = case_cipher();
        let mut results = Vec::with_capacity(input.steps.len());
        for step in &input.steps {
            results.push(run_step(step, &cipher, &runtime)?);
        }
        Ok(serde_json::to_value(results)?)
    }
}

fn run_step(
    step: &Step,
    cipher: &DbCipher,
    runtime: &Runtime,
) -> Result<StepResult, Box<HelperError>> {
    let team = match &step.team {
        None => None,
        Some(case) => Some(case_team(case, step.stored_encrypted, cipher)?),
    };
    let store = step.database.then(|| {
        CaseStore::new(
            team,
            step.find_failure,
            step.update_failure,
            step.update_missing,
        )
    });
    let access = TeamAccess {
        org_roles: Arc::new(CaseOrgRoles(step.org_admin)),
    };
    let cache = CaseCache::default();
    let audit = case_audit();
    let caller = LoggingCaller {
        user_id: step.caller.user_id.clone(),
        user_role: step.caller.user_role,
        team_id: None,
        api_key: step.caller.api_key.clone().map(SecretString::from),
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    };
    let store_ref: Option<&dyn TeamLoggingStore> = match &store {
        Some(store) => Some(store),
        None => None,
    };
    let outcome = match step.function {
        Function::Disable => Outcome::Disable(runtime.block_on(disable_team_logging(
            &DisableDeps {
                store: store_ref,
                access: &access,
                cache: &cache,
                audit: &audit,
            },
            &DisableCall {
                team_id: &step.team_id,
                caller: &caller,
                litellm_changed_by: step.changed_by.as_deref(),
            },
            cipher,
        ))),
        Function::Get => Outcome::Get(runtime.block_on(get_team_callbacks(
            &ReadDeps {
                store: store_ref,
                access: &access,
            },
            &ReadCall {
                team_id: &step.team_id,
                caller: &caller,
            },
            cipher,
        ))),
    };
    let (value, error) = match outcome {
        Outcome::Disable(Ok(response)) => (serde_json::to_value(response)?, None),
        Outcome::Get(Ok(response)) => (serde_json::to_value(response)?, None),
        Outcome::Disable(Err(failure)) | Outcome::Get(Err(failure)) => {
            (Value::Null, Some(error_out(&failure)?))
        }
    };
    let raw = store.as_ref().and_then(CaseStore::first_written);
    let (written, written_encrypted) = match raw {
        None => (None, false),
        Some(text) => written_view(&text, cipher)?,
    };
    let wrote = store.as_ref().is_some_and(CaseStore::wrote);
    Ok(StepResult {
        value,
        error,
        written,
        written_encrypted,
        wrote,
        refreshed: cache.refreshed(),
    })
}

// decrypt the row the way a reader would, so the two runtimes compare plaintext metadata
fn written_view(text: &str, cipher: &DbCipher) -> Result<(Option<Value>, bool), Box<HelperError>> {
    let parsed: Value = serde_json::from_str(text)?;
    let decrypted = transform_callback_vars(&parsed, &Transform::Decrypt(cipher));
    Ok((
        Some(decrypted),
        text.contains(CALLBACK_VAR_ENCRYPTED_PREFIX),
    ))
}

fn error_out(error: &TeamLoggingError) -> Result<ErrorOut, Box<HelperError>> {
    Ok(match error.failure() {
        TeamLoggingFailure::Detail(http) => ErrorOut {
            kind: "detail",
            status: Some(http.status.as_u16()),
            detail: serde_json::to_value(&http.detail)?,
            message: None,
            error_type: None,
            param: None,
            code: None,
        },
        TeamLoggingFailure::Proxy(exception) => ErrorOut {
            kind: "proxy",
            status: exception.code.parse::<u16>().ok(),
            detail: Value::Null,
            message: Some(exception.message.clone()),
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            code: Some(exception.code.clone()),
        },
    })
}
