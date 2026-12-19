use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_block::caller::Caller;
use betterlite_server_management::model_block::error::{BlockFailure, DB_NOT_CONNECTED};
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_block::request::BlockModelRequest;
use betterlite_server_management::model_block::service::{
    BlockedState, Dependencies, set_model_blocked_status,
};
use betterlite_server_management::model_block::store::{ModelBlockStore, StoreError};
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

// _set_model_blocked_status driven with a fake model table and a canned reload outcome, so persistence and every ordered failure are observable without a Postgres or a serving router.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    action: Action,
    model_id: String,
    store_model_in_db: bool,
    caller: CallerInput,
    #[serde(default)]
    row: Option<JsonObject>,
    // the ids the pinned proxy's llm_router serves; the service reads them as its config model ids
    #[serde(default)]
    router_ids: Vec<String>,
    reload: ReloadInput,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Block,
    Unblock,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallerInput {
    user_id: Option<String>,
    is_proxy_admin: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReloadInput {
    still_desired: Option<Vec<String>>,
    live_after: Option<Vec<String>>,
}

struct FakeStore {
    row: Option<JsonObject>,
    stored: Mutex<Option<JsonObject>>,
}

impl FakeStore {
    const fn new(row: Option<JsonObject>) -> Self {
        Self {
            row,
            stored: Mutex::new(None),
        }
    }

    fn stored_row(&self) -> Option<JsonObject> {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ModelBlockStore for FakeStore {
    fn connected(&self) -> bool {
        true
    }

    async fn find_row(&self, _model_id: &str) -> Result<Option<JsonObject>, StoreError> {
        Ok(self.row.clone())
    }

    async fn update_blocked(
        &self,
        model_id: &str,
        blocked: bool,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<JsonObject, StoreError> {
        let Some(found) = &self.row else {
            return Err(StoreError::MissingRow);
        };
        let mut updated = found.clone();
        updated.insert("model_id".to_owned(), Json::Text(model_id.to_owned()));
        updated.insert("blocked".to_owned(), Json::Bool(blocked));
        updated.insert("updated_by".to_owned(), Json::Text(updated_by.to_owned()));
        updated.insert("updated_at".to_owned(), Json::Text(updated_at.to_owned()));
        *self.stored.lock().unwrap_or_else(PoisonError::into_inner) = Some(updated.clone());
        Ok(updated)
    }
}

struct FakeReload {
    outcome: ReconcileOutcome,
}

#[async_trait]
impl WriteReload for FakeReload {
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        self.outcome.clone()
    }
}

#[derive(Debug, Serialize)]
struct RowReport {
    model_id: String,
    blocked: bool,
    updated_by: Json,
}

#[derive(Debug, Serialize)]
struct ErrorReport {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
}

#[derive(Debug, Serialize)]
struct Report {
    row: Option<RowReport>,
    stored: Option<RowReport>,
    error: Option<ErrorReport>,
}

// The clock the service renders into updated_at: the report omits the column, so any fixed instant matches the proxy's row.
const NOW_SECONDS: i64 = 1_704_164_645;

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
    let store = FakeStore::new(input.row.clone());
    let now = fixed_now()?;
    let dependencies = Dependencies {
        store: &store,
        store_model_in_db: input.store_model_in_db,
        config_model_ids: &input.router_ids,
        catalog: None,
        environment: None,
        now,
    };
    let mut reload = FakeReload {
        outcome: outcome(&input.reload),
    };
    let caller = Caller {
        user_id: input.caller.user_id.as_deref(),
        is_proxy_admin: input.caller.is_proxy_admin,
    };
    let request = BlockModelRequest {
        model_id: input.model_id.clone(),
    };
    let result = set_model_blocked_status(
        &request,
        &caller,
        blocked_state(input.action),
        &dependencies,
        &mut reload,
    )
    .await;
    let report = report_of(result, &store)?;
    serde_json::to_value(report).map_err(|error| helper_failure("Output", error.to_string()))
}

fn fixed_now() -> Result<DateTime<Utc>, Box<HelperError>> {
    DateTime::from_timestamp(NOW_SECONDS, 0).ok_or_else(|| {
        helper_failure(
            "RuntimeError",
            "the fixed clock is outside the supported range".to_owned(),
        )
    })
}

fn report_of(
    result: Result<JsonObject, BlockFailure>,
    store: &FakeStore,
) -> Result<Report, Box<HelperError>> {
    match result {
        Ok(row) => Ok(Report {
            row: Some(row_report(&row)),
            stored: store.stored_row().as_ref().map(row_report),
            error: None,
        }),
        Err(failure) => Ok(Report {
            row: None,
            stored: store.stored_row().as_ref().map(row_report),
            error: Some(error_report(failure)?),
        }),
    }
}

const fn blocked_state(action: Action) -> BlockedState {
    match action {
        Action::Block => BlockedState::Blocked,
        Action::Unblock => BlockedState::Unblocked,
    }
}

fn outcome(reload: &ReloadInput) -> ReconcileOutcome {
    ReconcileOutcome {
        still_desired: reload
            .still_desired
            .as_deref()
            .map(|names| names.iter().cloned().collect()),
        live_after: reload
            .live_after
            .as_deref()
            .map(|names| names.iter().cloned().collect()),
    }
}

fn row_report(row: &JsonObject) -> RowReport {
    RowReport {
        model_id: text_field(row, "model_id").unwrap_or_default(),
        blocked: matches!(row.get("blocked"), Some(Json::Bool(true))),
        updated_by: row.get("updated_by").cloned().unwrap_or(Json::Null),
    }
}

fn text_field(row: &JsonObject, name: &str) -> Option<String> {
    let Some(Json::Text(text)) = row.get(name) else {
        return None;
    };
    Some(text.clone())
}

fn error_report(failure: BlockFailure) -> Result<ErrorReport, Box<HelperError>> {
    match failure {
        BlockFailure::Proxy(exception) => Ok(proxy_error_report(&exception)),
        BlockFailure::DatabaseNotConnected => Err(helper_failure(
            "DatabaseNotConnected",
            DB_NOT_CONNECTED.to_owned(),
        )),
    }
}

fn proxy_error_report(exception: &ProxyException) -> ErrorReport {
    ErrorReport {
        message: exception.message.clone(),
        error_type: exception.error_type.clone(),
        param: exception.param.clone(),
        code: exception.code.clone(),
    }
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
