use std::sync::Arc;

use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::CALLBACK_VAR_ENCRYPTED_PREFIX;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::team_callback_policy::audit::TeamCallbackAudit;
use betterlite_server_management::team_logging_controls::caller::LoggingCaller;
use betterlite_server_management::team_logging_controls::disable::{
    DisableCall, DisableDeps, disable_team_logging,
};
use betterlite_server_management::team_logging_controls::error::{
    TeamLoggingError, TeamLoggingFailure,
};
use betterlite_server_management::team_logging_controls::read::{
    ReadCall, ReadDeps, get_team_callbacks,
};
use betterlite_server_management::team_logging_controls::store::TeamLoggingStore;
use secrecy::SecretString;
use serde::Serialize;
use serde_json::Value;
use tokio::runtime::{Builder, Runtime};

use super::fixture::{CaseCache, CaseOrgRoles, CaseStore, case_audit, case_cipher, case_team};
use super::input::{Function, Input, Step};

pub(crate) fn run(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let cipher = case_cipher();
    let mut results = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        results.push(run_step(step, &cipher, &runtime)?);
    }
    Ok(serde_json::to_value(results)?)
}

struct CaseDeps {
    store: Option<CaseStore>,
    access: TeamAccess,
    cache: CaseCache,
    audit: TeamCallbackAudit,
    caller: LoggingCaller,
}

impl CaseDeps {
    fn store_ref(&self) -> Option<&dyn TeamLoggingStore> {
        self.store
            .as_ref()
            .map(|case_store| -> &dyn TeamLoggingStore { case_store })
    }
}

// A bool on the wire; the newtype keeps struct_excessive_bools off the step result.
#[derive(Debug, Serialize)]
#[serde(transparent)]
struct WireBool(bool);

#[derive(Debug, Serialize)]
struct StepResult {
    value: Value,
    error: Option<ErrorOut>,
    written: Option<Value>,
    written_encrypted: WireBool,
    wrote: bool,
    refreshed: bool,
}

// the normalized exception: an HTTPException body, or the ProxyException envelope LiteLLM re-raises
#[derive(Debug, Serialize)]
struct ErrorOut {
    kind: &'static str,
    status: Option<u16>,
    detail: Value,
    error_type: Option<String>,
    param: Option<String>,
    code: Option<String>,
}

fn run_step(
    step: &Step,
    cipher: &DbCipher,
    runtime: &Runtime,
) -> Result<StepResult, Box<HelperError>> {
    let deps = case_deps(step, cipher)?;
    let (value, error) = run_endpoint(step, &deps, cipher, runtime)?;
    let raw = deps.store.as_ref().and_then(CaseStore::first_written);
    let (written, written_encrypted) = written_view(raw.as_deref(), cipher)?;
    Ok(StepResult {
        value,
        error,
        written,
        written_encrypted: WireBool(written_encrypted),
        wrote: deps.store.as_ref().is_some_and(CaseStore::wrote),
        refreshed: deps.cache.refreshed(),
    })
}

fn case_deps(step: &Step, cipher: &DbCipher) -> Result<CaseDeps, Box<HelperError>> {
    let team = case_team_for(step, cipher)?;
    Ok(CaseDeps {
        store: case_store(step, team),
        access: TeamAccess {
            org_roles: Arc::new(CaseOrgRoles(step.org_admin.0)),
        },
        cache: CaseCache::default(),
        audit: case_audit(),
        caller: case_caller(step),
    })
}

fn case_team_for(
    step: &Step,
    cipher: &DbCipher,
) -> Result<Option<LiteLLMTeamTable>, Box<HelperError>> {
    step.team
        .as_ref()
        .map(|case| case_team(case, step.stored_encrypted.0, cipher))
        .transpose()
}

fn case_store(step: &Step, team: Option<LiteLLMTeamTable>) -> Option<CaseStore> {
    if !step.database.0 {
        return None;
    }
    Some(CaseStore::new(
        team,
        step.find_failure,
        step.update_failure,
        step.update_missing.0,
    ))
}

fn case_caller(step: &Step) -> LoggingCaller {
    LoggingCaller {
        user_id: step.caller.user_id.clone(),
        user_role: step.caller.user_role,
        team_id: None,
        api_key: step.caller.api_key.clone().map(SecretString::from),
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

fn run_endpoint(
    step: &Step,
    deps: &CaseDeps,
    cipher: &DbCipher,
    runtime: &Runtime,
) -> Result<(Value, Option<ErrorOut>), Box<HelperError>> {
    match step.function {
        Function::Disable => {
            let result = runtime.block_on(disable_team_logging(
                &DisableDeps {
                    store: deps.store_ref(),
                    access: &deps.access,
                    cache: &deps.cache,
                    audit: &deps.audit,
                },
                &DisableCall {
                    team_id: &step.team_id,
                    caller: &deps.caller,
                    litellm_changed_by: step.changed_by.as_deref(),
                },
                cipher,
            ));
            outcome_values(result)
        }
        Function::Get => {
            let result = runtime.block_on(get_team_callbacks(
                &ReadDeps {
                    store: deps.store_ref(),
                    access: &deps.access,
                },
                &ReadCall {
                    team_id: &step.team_id,
                    caller: &deps.caller,
                },
                cipher,
            ));
            outcome_values(result)
        }
    }
}

fn outcome_values<R: Serialize>(
    result: Result<R, TeamLoggingError>,
) -> Result<(Value, Option<ErrorOut>), Box<HelperError>> {
    match result {
        Ok(response) => Ok((serde_json::to_value(response)?, None)),
        Err(failure) => Ok((Value::Null, Some(error_out(&failure)?))),
    }
}

// decrypt the row the way a reader would, so the two runtimes compare plaintext metadata
fn written_view(
    text: Option<&str>,
    cipher: &DbCipher,
) -> Result<(Option<Value>, bool), Box<HelperError>> {
    let Some(stored) = text else {
        return Ok((None, false));
    };
    let parsed: Value = serde_json::from_str(stored)?;
    let decrypted = transform_callback_vars(&parsed, &Transform::Decrypt(cipher));
    Ok((
        Some(decrypted),
        stored.contains(CALLBACK_VAR_ENCRYPTED_PREFIX),
    ))
}

fn error_out(error: &TeamLoggingError) -> Result<ErrorOut, Box<HelperError>> {
    Ok(match error.failure() {
        TeamLoggingFailure::Detail(http) => ErrorOut {
            kind: "detail",
            status: Some(http.status.as_u16()),
            detail: serde_json::to_value(&http.detail)?,
            error_type: None,
            param: None,
            code: None,
        },
        TeamLoggingFailure::Proxy(exception) => ErrorOut {
            kind: "proxy",
            status: exception.code.parse::<u16>().ok(),
            detail: Value::Null,
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            code: Some(exception.code.clone()),
        },
    })
}
