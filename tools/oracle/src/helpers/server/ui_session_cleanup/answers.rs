use std::sync::Arc;

use betterlite_auth::user_roles::UserRole;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::ui_session_cleanup::error::CleanupError;
use betterlite_server_management::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use betterlite_server_management::ui_session_cleanup::ports::SessionCleanupLock;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};

use super::support::{
    DeleteCall, FakeDeleter, FakeHook, FakeLock, FakeRows, FixedClock, HookCall, QueryCall, Shared,
    guard, shared, token_rows,
};
use super::{CallInput, Input, LockMode, failure};

pub(super) async fn answer(input: &Input) -> HelperResult {
    let mut answers = Vec::with_capacity(input.calls.len());
    for call in &input.calls {
        answers.push(answer_call(call).await?);
    }
    Ok(json!({ "calls": answers }))
}

async fn answer_call(call: &CallInput) -> HelperResult {
    let record = shared();
    let rows = FakeRows {
        record: Arc::clone(&record),
        rows: token_rows(&call.rows).map_err(|error| failure("ValueError", error.to_string()))?,
    };
    let lock: Option<Box<dyn SessionCleanupLock>> = match call.lock {
        LockMode::Absent => None,
        mode => Some(Box::new(FakeLock {
            record: Arc::clone(&record),
            mode,
        })),
    };
    let deleter = FakeDeleter {
        record: Arc::clone(&record),
        response: call.delete.response.clone(),
        rows: token_rows(&call.delete.rows)
            .map_err(|error| failure("ValueError", error.to_string()))?,
        failure: call.delete.failure,
    };
    let hook = FakeHook {
        record: Arc::clone(&record),
        failure: call.hook.failure,
    };
    let clock = FixedClock { now: call.now };
    let manager = ExpiredUiSessionCleanupManager {
        rows: &rows,
        lock: lock.as_deref(),
        deleter: &deleter,
        hook: &hook,
        clock: &clock,
        batch_size: call.batch_size,
    };
    let result = manager.cleanup_expired_keys().await;
    Ok(call_state(&record, result))
}

fn call_state(record: &Shared, result: Result<i64, CleanupError>) -> Value {
    let state = guard(record);
    let (count, release_failed) = match result {
        Ok(count) => (Some(count), false),
        Err(CleanupError::Release(_)) => (None, true),
    };
    json!({
        "count": count,
        "release_failed": release_failed,
        "journal": &state.journal,
        "queries": state.queries.iter().map(query_state).collect::<Vec<Value>>(),
        "deletions": state.deletions.iter().map(delete_state).collect::<Vec<Value>>(),
        "hooks": state.hooks.iter().map(hook_state).collect::<Vec<Value>>(),
    })
}

fn query_state(call: &QueryCall) -> Value {
    json!({
        "team_id": &call.team_id,
        "before": call.before.to_rfc3339(),
        "take": call.take,
    })
}

fn delete_state(call: &DeleteCall) -> Value {
    json!({
        "tokens": &call.tokens,
        "user_id": &call.caller.user_id,
        "user_role": role_text(call.caller.user_role),
        "api_key": exposed(call.caller.api_key.as_ref()),
        "token": exposed(call.caller.token.as_ref()),
        "changed_by": &call.changed_by,
    })
}

fn hook_state(call: &HookCall) -> Value {
    json!({
        "keys": &call.request.keys,
        "rows": call
            .rows
            .iter()
            .map(|row| row.token.as_ref().map(|token| token.expose_secret().to_owned()))
            .collect::<Vec<Option<String>>>(),
        "response": &call.response,
        "user_id": &call.caller.user_id,
        "user_role": role_text(call.caller.user_role),
        "api_key": exposed(call.caller.api_key.as_ref()),
        "token": exposed(call.caller.token.as_ref()),
        "changed_by": &call.changed_by,
    })
}

fn role_text(role: Option<UserRole>) -> Option<String> {
    role.map(|role| role.to_string())
}

fn exposed(secret: Option<&SecretString>) -> Option<String> {
    secret.map(|value| value.expose_secret().to_owned())
}
