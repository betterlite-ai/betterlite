use std::collections::BTreeMap;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::response::IntoResponse as _;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::proxy_request_contracts::budget::BudgetDeleteRequest;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::row::BudgetRow;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::{BudgetStore, BudgetStoreError};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(answer(input))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    route: Route,
    caller_role: String,
    #[serde(default)]
    budget_id: String,
    #[serde(default)]
    row: Option<Value>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Route {
    Settings,
    List,
    Delete,
}

struct ReplayStore {
    row: Option<BudgetRow>,
}

#[async_trait]
impl BudgetStore for ReplayStore {
    async fn create(
        &self,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        Err(BudgetStoreError::MissingRow)
    }

    async fn update(
        &self,
        _budget_id: &str,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(None)
    }

    async fn find_one(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(self
            .row
            .as_ref()
            .filter(|row| row.budget_id.as_deref() == Some(budget_id))
            .cloned())
    }

    async fn find_many(&self, _budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(self.row.as_slice().to_vec())
    }

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(self.row.as_slice().to_vec())
    }

    async fn delete(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(self
            .row
            .as_ref()
            .filter(|row| row.budget_id.as_deref() == Some(budget_id))
            .cloned())
    }
}

fn stored_row(input: &Input) -> Result<Option<BudgetRow>, Box<HelperError>> {
    let Some(row) = input.row.as_ref() else {
        return Ok(None);
    };
    BudgetRow::decode_row(&serde_json::to_string(row)?)
        .map(Some)
        .map_err(|error| failure(error.to_string()))
}

// The key the Python helper's dependency override builds: only user_role, as B052 reads it off a key.
fn caller_for(role: &str) -> Result<Caller, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("user_role".to_owned(), JsonData::String(role.to_owned()));
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| failure(error.to_string()))?;
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    principal.source_key = SourceKey(Some(key));
    Caller::from_principal(&principal).map_err(|error| failure(error.to_string()))
}

async fn answer(input: &Input) -> HelperResult {
    let caller = caller_for(&input.caller_role)?;
    let store = ReplayStore {
        row: stored_row(input)?,
    };
    let context = BudgetContext {
        store: Some(&store),
        caller: &caller,
    };
    match input.route {
        Route::Settings => match context.settings(&input.budget_id).await {
            Ok(descriptors) => Ok(success(serde_json::to_value(descriptors)?)),
            Err(error) => error_answer(error).await,
        },
        Route::List => match context.list().await {
            Ok(rows) => Ok(success(serde_json::to_value(rows)?)),
            Err(error) => error_answer(error).await,
        },
        Route::Delete => match context
            .delete(BudgetDeleteRequest {
                id: input.budget_id.clone(),
            })
            .await
        {
            Ok(row) => Ok(success(serde_json::to_value(row)?)),
            Err(error) => error_answer(error).await,
        },
    }
}

fn success(body: Value) -> Value {
    json!({"status": 200_u16, "body": body})
}

// FastAPI's HTTPException answer, or the server's generic 500 body, as the route itself writes it.
async fn error_answer(error: BudgetApiError) -> Result<Value, Box<HelperError>> {
    let response = error.into_response();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes)?;
    Ok(json!({"status": status, "body": body}))
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        message,
        status: None,
        error_type: None,
        param: None,
        code: None,
        class: String::from("Internal"),
    })
}
