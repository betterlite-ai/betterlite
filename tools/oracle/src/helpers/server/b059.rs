use std::collections::BTreeMap;

use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::customer_create::rows::CustomerResponse;
use betterlite_server_management::customer_read::error::{
    CustomerActivityError, CustomerCaught, CustomerReadError,
};
use betterlite_server_management::customer_read::service::{end_user_info, list_end_users};
use betterlite_server_management::customer_read::{
    CUSTOMER_READ_ROUTES, CustomerDailyActivityQuery, CustomerDailyActivityRequest,
    customer_daily_activity,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use self::support::{Recorder, Script};

mod support;

const DEFAULT_PAGE: i64 = 1;
const DEFAULT_PAGE_SIZE: i64 = 10;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RowInput {
    user_id: String,
    blocked: bool,
    alias: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InfoStep {
    database: bool,
    end_user_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListStep {
    database: bool,
    role: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActivityStep {
    database: bool,
    role: Option<String>,
    end_user_ids: Option<String>,
    exclude_end_user_ids: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Input {
    rows: Vec<RowInput>,
    info: Vec<InfoStep>,
    list: Vec<ListStep>,
    activity: Vec<ActivityStep>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let store = Script::new(input);
        let activity = Recorder::new();
        let info = info_answers(&runtime, &store, &input.info);
        let list = list_answers(&runtime, &store, &input.list);
        let activity_answers = activity_answers(&runtime, &store, &activity, &input.activity)?;
        Ok(json!({
            "routes": routes_view(),
            "info": info,
            "list": list,
            "activity": activity_answers,
        }))
    }
}

fn info_answers(runtime: &Runtime, store: &Script, steps: &[InfoStep]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| {
            let database = step.database.then_some(store);
            info_answer(runtime.block_on(end_user_info(database, &step.end_user_id)))
        })
        .collect()
}

fn list_answers(runtime: &Runtime, store: &Script, steps: &[ListStep]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| {
            let database = step.database.then_some(store);
            list_answer(runtime.block_on(list_end_users(database, step.role.as_deref())))
        })
        .collect()
}

fn activity_answers(
    runtime: &Runtime,
    store: &Script,
    activity: &Recorder,
    steps: &[ActivityStep],
) -> Result<Vec<Value>, Box<HelperError>> {
    let mut answers = Vec::with_capacity(steps.len());
    for step in steps {
        store.clear_events();
        let database = step.database.then_some(store);
        let answer = runtime.block_on(customer_daily_activity(
            database,
            step.role.as_deref(),
            activity_query(step),
            activity,
        ));
        answers.push(activity_answer(answer, activity.latest(), &store.events())?);
    }
    Ok(answers)
}

fn activity_query(step: &ActivityStep) -> CustomerDailyActivityQuery {
    CustomerDailyActivityQuery {
        end_user_ids: step.end_user_ids.clone(),
        exclude_end_user_ids: step.exclude_end_user_ids.clone(),
        start_date: step.start_date.clone(),
        end_date: step.end_date.clone(),
        model: step.model.clone(),
        api_key: step.api_key.clone(),
        page: step.page.unwrap_or(DEFAULT_PAGE),
        page_size: step.page_size.unwrap_or(DEFAULT_PAGE_SIZE),
    }
}

fn info_answer(answer: Result<CustomerResponse, CustomerReadError>) -> Value {
    match answer {
        Ok(row) => json!({"status": 200, "body": row}),
        Err(error) => json!({"status": read_status(&error)}),
    }
}

fn list_answer(answer: Result<Vec<CustomerResponse>, CustomerReadError>) -> Value {
    match answer {
        Ok(rows) => json!({"status": 200, "body": rows}),
        Err(error) => json!({"status": read_status(&error)}),
    }
}

fn read_status(error: &CustomerReadError) -> u16 {
    match error.caught() {
        CustomerCaught::Http {
            status_code,
            detail: _,
        } => status_code,
        CustomerCaught::Proxy(proxy) => proxy.code.parse::<u16>().unwrap_or(500),
        CustomerCaught::Failure {
            message: _,
            status_code,
        } => status_code.unwrap_or(500),
    }
}

fn activity_answer(
    answer: Result<DailySpendPage, CustomerActivityError>,
    request: Option<CustomerDailyActivityRequest>,
    events: &[String],
) -> Result<Value, Box<HelperError>> {
    match (answer, request) {
        (Ok(_page), Some(request)) => Ok(json!({
            "status": 200,
            "call": call_view(&request),
            "events": events,
        })),
        (Ok(_page), None) => {
            Err::<Value, String>("the activity service received no request".to_owned())
                .or_value_error()
        }
        (Err(error), _) => Ok(json!({
            "status": error.status_code(),
            "events": events,
        })),
    }
}

fn call_view(request: &CustomerDailyActivityRequest) -> Value {
    let exclude = (!request.exclude_entity_ids.is_empty()).then_some(&request.exclude_entity_ids);
    json!({
        "table_name": request.table.metadata().table_name,
        "entity_id_field": request.entity_id_field,
        "entity_id": &request.entity_ids,
        "entity_metadata_field": metadata_view(&request.entity_metadata),
        "exclude_entity_ids": exclude,
        "start_date": &request.filters.start_date,
        "end_date": &request.filters.end_date,
        "model": &request.filters.model,
        "api_key": &request.filters.api_key,
        "page": request.filters.page,
        "page_size": request.filters.page_size,
    })
}

// end_user_id -> {alias: text or null}, the map LiteLLM passes as entity_metadata_field
fn metadata_view(metadata: &BTreeMap<String, Option<String>>) -> BTreeMap<String, Value> {
    metadata
        .iter()
        .map(|(end_user_id, alias)| {
            let alias_value = alias
                .as_ref()
                .map_or(Value::Null, |text| Value::String(text.clone()));
            (end_user_id.clone(), json!({"alias": alias_value}))
        })
        .collect()
}

fn routes_view() -> Vec<Value> {
    let mut routes = CUSTOMER_READ_ROUTES;
    routes.sort_by_key(|route| route.path);
    routes
        .into_iter()
        .map(|route| json!({"path": route.path, "documented": route.documented}))
        .collect()
}
