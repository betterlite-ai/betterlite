use std::sync::{Arc, Mutex, PoisonError};

use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::ui_session_cleanup::error::CleanupError;
use betterlite_server_management::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use betterlite_server_management::ui_session_cleanup::ports::SessionCleanupLock;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::support::{
    DeleteCall, FakeDeleter, FakeHook, FakeLock, FakeRows, FixedClock, HookCall, QueryCall, Record,
    Shared, token_rows,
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
    let record = Arc::new(Mutex::new(Record::default()));
    let rows = FakeRows {
        record: Arc::clone(&record),
        rows: token_rows(&call.rows).map_err(|error| failure("ValueError", error.to_string()))?,
    };
    let lock: Option<Box<dyn SessionCleanupLock>> = match call.lock {
        LockMode::Absent => None,
        LockMode::NoCache
        | LockMode::DeniedFalse
        | LockMode::DeniedNull
        | LockMode::Acquired
        | LockMode::ReleaseFails => Some(Box::new(FakeLock {
            record: Arc::clone(&record),
            mode: call.lock,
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
    Ok(call_state(&record, &result))
}

fn call_state(record: &Shared, result: &Result<i64, CleanupError>) -> Value {
    let state = record.lock().unwrap_or_else(PoisonError::into_inner);
    let (count, release_failed) = match result {
        Ok(count) => (Some(*count), false),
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
        "user_role": call.caller.user_role.map(|role| role.to_string()),
        "api_key": call.caller.api_key.as_ref().map(|secret| secret.expose_secret().to_owned()),
        "token": call.caller.token.as_ref().map(|secret| secret.expose_secret().to_owned()),
        "changed_by": &call.changed_by,
    })
}

fn hook_state(call: &HookCall) -> Value {
    let user_id = &call.caller.user_id;
    let role = call.caller.user_role.map(|role| role.to_string());
    let api_key = call
        .caller
        .api_key
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    let auth_token = call
        .caller
        .token
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    let changed_by = &call.changed_by;
    json!({
        "keys": &call.request.keys,
        "rows": call.rows.iter().map(|row| row.token.as_ref().map(|token| token.expose_secret().to_owned())).collect::<Vec<Option<String>>>(),
        "response": &call.response,
        "user_id": user_id,
        "user_role": role,
        "api_key": api_key,
        "token": auth_token,
        "changed_by": changed_by,
    })
}
