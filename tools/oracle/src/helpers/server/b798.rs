use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use betterlite_analytics::canonical_date::{
    PublicFailure, parse_canonical_date_range, raise_public,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::user_activity::error::UserActivityError;
use betterlite_server_management::user_activity::get_user_daily_activity;
use betterlite_server_management::user_activity::metadata::{
    UserMetadata, UserMetadataResolver, UserRows, UserRowsFuture,
};
use betterlite_server_management::user_activity::pages::{
    PageFailure, UserActivityPageRequest, UserActivityPages,
};
use betterlite_server_management::user_activity::query::UserActivityQuery;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
enum Call {
    Metadata(Box<MetadataCall>),
    Endpoint(Box<EndpointCall>),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataCall {
    records: Vec<Option<String>>,
    users: Vec<UserRow>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<UserRole>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointCall {
    #[serde(default)]
    caller: Caller,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    start_date: Option<String>,
    #[serde(default)]
    end_date: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default = "default_page")]
    page: i64,
    #[serde(default = "default_page_size")]
    page_size: i64,
    #[serde(default)]
    timezone: Option<i64>,
    #[serde(default)]
    include_current_utc_day: bool,
    #[serde(default)]
    database: bool,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    records: Vec<Option<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserRow {
    #[serde(rename = "user_id")]
    id: String,
    #[serde(default, rename = "user_email")]
    email: Option<String>,
    #[serde(default, rename = "user_alias")]
    alias: Option<String>,
}

const fn default_page() -> i64 {
    1
}

const fn default_page_size() -> i64 {
    50
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build()?;
        let answers = input
            .calls
            .iter()
            .map(|call| runtime.block_on(answer(call)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Value::Array(answers))
    }
}

async fn answer(call: &Call) -> HelperResult {
    match call {
        Call::Metadata(metadata) => metadata_answer(metadata).await,
        Call::Endpoint(endpoint) => endpoint_answer(endpoint).await,
    }
}

async fn metadata_answer(call: &MetadataCall) -> HelperResult {
    let users = call
        .users
        .iter()
        .map(user_table)
        .collect::<Result<Vec<_>, _>>()?;
    let metadata = UserMetadataResolver::new(Arc::new(FakeRows { users }))
        .resolve(call.records.clone())
        .await;
    Ok(json!({"metadata": metadata}))
}

fn user_table(row: &UserRow) -> Result<LiteLLMUserTable, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(row.id.clone()));
    if let Some(address) = &row.email {
        fields.insert("user_email".to_owned(), JsonData::String(address.clone()));
    }
    if let Some(name) = &row.alias {
        fields.insert("user_alias".to_owned(), JsonData::String(name.clone()));
    }
    let text = serde_json::to_string(&JsonData::Object(fields))?;
    Ok(serde_json::from_str(&text)?)
}

struct FakeRows {
    users: Vec<LiteLLMUserTable>,
}

impl UserRows for FakeRows {
    fn users_by_id(&self, ids: &[String]) -> UserRowsFuture<'_> {
        let selected = self
            .users
            .iter()
            .filter(|row| ids.contains(&row.user_id))
            .cloned()
            .collect::<Vec<_>>();
        Box::pin(async move { Ok(selected) })
    }
}

fn caller_key(caller: &Caller) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    if let Some(user_id) = &caller.user_id {
        fields.insert("user_id".to_owned(), JsonData::String(user_id.clone()));
    }
    if let Some(role) = caller.user_role {
        fields.insert("user_role".to_owned(), JsonData::String(role.to_string()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

async fn endpoint_answer(call: &EndpointCall) -> HelperResult {
    let auth = caller_key(&call.caller)?;
    let query = UserActivityQuery {
        start_date: call.start_date.clone(),
        end_date: call.end_date.clone(),
        model: call.model.clone(),
        api_key_hash: call.api_key.clone(),
        user_id: call.user_id.clone(),
        page: call.page,
        page_size: call.page_size,
        timezone: call.timezone,
        include_current_utc_day: call.include_current_utc_day,
    };
    let database = call.database.then_some(PostgresStore { pool: None });
    let pages = FakePages {
        failure: call.failure.clone(),
        records: call.records.clone(),
    };
    match get_user_daily_activity(database.as_ref(), &query, &auth, &pages).await {
        Ok(page) => Ok(page),
        Err(error) => Ok(raised(&error)),
    }
}

fn raised(error: &UserActivityError) -> Value {
    json!({
        "raised": {
            "status_code": error.status_code(),
            "detail": {"error": error.to_string()},
        }
    })
}

struct Forwarded {
    entity_ids: Option<Vec<String>>,
    start_date: String,
    end_date: String,
    model: Option<String>,
    api_key: Option<String>,
    page: i64,
    page_size: i64,
    timezone_offset_minutes: Option<i64>,
    include_current_utc_day: bool,
}

impl Forwarded {
    fn new(request: &UserActivityPageRequest) -> Self {
        Self {
            entity_ids: request.entity_ids.clone(),
            start_date: request.start_date.clone(),
            end_date: request.end_date.clone(),
            model: request.model.clone(),
            api_key: request.api_key_hash.clone(),
            page: request.page,
            page_size: request.page_size,
            timezone_offset_minutes: request.timezone_offset_minutes,
            include_current_utc_day: request.include_current_utc_day,
        }
    }

    fn json(&self, metadata: &UserMetadata) -> Value {
        json!({
            "endpoint": {
                "entity_ids": self.entity_ids,
                "start_date": self.start_date,
                "end_date": self.end_date,
                "model": self.model,
                "api_key": self.api_key,
                "page": self.page,
                "page_size": self.page_size,
                "timezone_offset_minutes": self.timezone_offset_minutes,
                "include_current_utc_day": self.include_current_utc_day,
            },
            "metadata": metadata,
        })
    }
}

struct FakePages {
    failure: Option<String>,
    records: Vec<Option<String>>,
}

impl UserActivityPages for FakePages {
    type Page = Value;

    fn page(
        &self,
        _database: &PostgresStore,
        request: &UserActivityPageRequest,
        users: UserMetadataResolver,
    ) -> impl Future<Output = Result<Self::Page, PageFailure>> + Send {
        let failure = self.failure.clone();
        let records = self.records.clone();
        let start_date = request.start_date.clone();
        let end_date = request.end_date.clone();
        let forwarded = Forwarded::new(request);
        async move {
            validate_dates(&start_date, &end_date)?;
            if let Some(message) = failure {
                return Err(PageFailure::Failed { message });
            }
            let metadata = users.resolve(records).await;
            Ok(forwarded.json(&metadata))
        }
    }
}

fn validate_dates(start_date: &str, end_date: &str) -> Result<(), PageFailure> {
    match parse_canonical_date_range(Some(start_date), Some(end_date)) {
        Ok(_) => Ok(()),
        Err(range) => Err(PageFailure::Public(raise_public(
            PublicFailure::InvalidDateRange(range),
        ))),
    }
}
