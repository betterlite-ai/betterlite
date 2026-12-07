use std::error::Error;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_hash::KeyHash;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::key_list_filters::alias_scope::apply_non_admin_alias_scope;
use betterlite_server::key_list_filters::error::KeyListFiltersError;
use betterlite_server::key_list_filters::ports::KeyListFiltersStore;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::key_list::aliases::{AliasStore, AliasStoreError, run_aliases};
use betterlite_server_management::key_list::error::ScopeFailure;
use betterlite_server_management::key_list::query::AliasesParams;
use betterlite_server_management::key_list::scope::{AliasScope, AliasScopeSql};
use betterlite_server_management::key_query_plan::sql::{RenderedQuery, SqlValue};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    user_id: Option<String>,
    user_role: Option<UserRole>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserRow {
    user_id: String,
    teams: Vec<String>,
}

// one key_aliases call with the rows the fake database returns for it
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    caller: Caller,
    user_row: Option<UserRow>,
    page: i64,
    size: i64,
    search: Option<String>,
    team_id: Option<String>,
    total_count: i64,
    alias_rows: Vec<String>,
}

#[derive(Debug)]
struct CallFailed;

impl<E: Error> From<E> for CallFailed {
    fn from(_: E) -> Self {
        Self
    }
}

impl From<CallFailed> for HelperError {
    fn from(_: CallFailed) -> Self {
        Self {
            class: String::from("ValueError"),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: String::from(
                "the b782 case input does not decode or the alias endpoint failed",
            ),
        }
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let outcomes = input
            .calls
            .iter()
            .map(answer)
            .collect::<Result<Vec<Value>, CallFailed>>()
            .map_err(HelperError::from)?;
        Ok(Value::Array(outcomes))
    }
}

fn answer(call: &Call) -> Result<Value, CallFailed> {
    let caller = TeamCaller {
        user_id: call.caller.user_id.clone(),
        user_role: call.caller.user_role,
        team_id: None,
        team_service_account: false,
    };
    let filters = ScriptFilters {
        user: call
            .user_row
            .as_ref()
            .map(|row| {
                serde_json::from_value(json!({"user_id": &row.user_id, "teams": &row.teams}))
            })
            .transpose()?,
    };
    let store = ScriptAliasStore::new(call.total_count, call.alias_rows.clone());
    let scope = ScriptAliasScope {
        caller: &caller,
        filters: &filters,
    };
    let params = AliasesParams {
        page: call.page,
        size: call.size,
        search: call.search.clone(),
        team_id: call.team_id.clone(),
    };
    let store_ref: &dyn AliasStore = &store;
    let response = runtime()?
        .block_on(run_aliases(Some(store_ref), &scope, &caller, params))
        .map_err(|error| *error)?;
    let value = serde_json::to_value(&response)?;
    Ok(json!({
        "value": value,
        "error": null,
        "warnings": [],
        "effects": call_effects(&store),
    }))
}

// the two alias reads the endpoint made, as the script reports them back
fn call_effects(store: &ScriptAliasStore) -> Vec<Value> {
    store
        .queries()
        .iter()
        .map(|query| {
            let params: Vec<Value> = query.params.iter().map(param_value).collect();
            json!({"sql": &query.sql, "params": params})
        })
        .collect()
}

// the caller's user row is the only read the non-admin alias scope makes
struct ScriptFilters {
    user: Option<LiteLLMUserTable>,
}

#[async_trait]
impl KeyListFiltersStore for ScriptFilters {
    async fn user_row(
        &self,
        _user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, KeyListFiltersError> {
        Ok(self.user.clone())
    }

    async fn key_by_hash(
        &self,
        _key_hash: &KeyHash,
    ) -> Result<Option<LiteLLMVerificationToken>, KeyListFiltersError> {
        Ok(None)
    }
}

// the non-admin scope binder B781 owns, called exactly as the server route calls it
struct ScriptAliasScope<'scope> {
    caller: &'scope TeamCaller,
    filters: &'scope ScriptFilters,
}

#[async_trait]
impl AliasScope for ScriptAliasScope<'_> {
    async fn alias_scope(&self, bound_before: &[String]) -> Result<AliasScopeSql, ScopeFailure> {
        let mut params: Vec<JsonData> =
            bound_before.iter().cloned().map(JsonData::String).collect();
        let before = params.len();
        let mut where_parts: Vec<String> = Vec::new();
        if let Err(error) =
            apply_non_admin_alias_scope(self.caller, self.filters, &mut params, &mut where_parts)
                .await
        {
            return Err(ScopeFailure::Read(error.to_string()));
        }
        let mut appended = Vec::new();
        for value in params.into_iter().skip(before) {
            let JsonData::String(text) = value else {
                return Err(ScopeFailure::Read(String::from(
                    "the alias scope bound a non-string parameter",
                )));
            };
            appended.push(text);
        }
        Ok(AliasScopeSql {
            params: appended,
            where_parts,
        })
    }
}

// the two reads key_aliases makes, answering the rows the case scripts
struct ScriptAliasStore {
    total_count: i64,
    alias_rows: Vec<String>,
    queries: Mutex<Vec<RenderedQuery>>,
}

impl ScriptAliasStore {
    const fn new(total_count: i64, alias_rows: Vec<String>) -> Self {
        Self {
            total_count,
            alias_rows,
            queries: Mutex::new(Vec::new()),
        }
    }

    fn queries(&self) -> Vec<RenderedQuery> {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl AliasStore for ScriptAliasStore {
    async fn count(&self, query: &RenderedQuery) -> Result<Option<i64>, AliasStoreError> {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query.clone());
        Ok(Some(self.total_count))
    }

    async fn aliases(&self, query: &RenderedQuery) -> Result<Vec<String>, AliasStoreError> {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query.clone());
        Ok(self.alias_rows.clone())
    }
}

fn param_value(value: &SqlValue) -> Value {
    match value {
        SqlValue::Text(text) => Value::String(text.clone()),
        SqlValue::TextList(values) => json!(values),
        SqlValue::Bool(flag) => Value::Bool(*flag),
        SqlValue::Timestamp(stamp) => Value::String(stamp.to_string()),
        SqlValue::BigInt(number) => json!(number),
    }
}

fn runtime() -> Result<Runtime, CallFailed> {
    Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(CallFailed::from)
}
