use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::header::CONTENT_TYPE;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::AuthInput;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::Helper;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server::management::budget_list::BudgetListState;
use betterlite_server::management::budget_list::item::BudgetListItem;
use betterlite_server::management::budget_list::router;
use betterlite_server::management::budget_list::store::BudgetListError;
use betterlite_server::management::budget_list::store::BudgetListStore;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::list_api::plan::types::Predicate;
use betterlite_server_management::list_api::plan::types::QueryPlan;
use betterlite_server_management::management_envelopes::ProblemDetail;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio::runtime::Builder;
use tower::ServiceExt as _;

const BUDGETS_PATH: &str = "/management/v1/budgets";
const TIMESTAMP: &str = "%Y-%m-%dT%H:%M:%S%.f";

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
pub(crate) struct Input {
    #[serde(default)]
    caller_role: Option<String>,
    database: bool,
    fail: bool,
    total: u64,
    #[serde(default)]
    rows: Vec<RowInput>,
    query: String,
}

#[derive(Deserialize)]
struct RowInput {
    budget_id: String,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    soft_budget: Option<Decimal>,
    #[serde(default)]
    tpm_limit: Option<BigInt>,
    #[serde(default)]
    rpm_limit: Option<BigInt>,
    #[serde(default)]
    tpd_limit: Option<BigInt>,
    #[serde(default)]
    budget_duration: Option<String>,
    #[serde(default)]
    budget_reset_at: Option<String>,
    created_at: String,
    updated_at: String,
}

// Prisma's raw query hands BigInt columns back as decimal strings; a case may give either form
#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum BigInt {
    Number(i64),
    Text(String),
}

impl BigInt {
    fn into_i64(self) -> Result<i64, Box<HelperError>> {
        match self {
            Self::Number(number) => Ok(number),
            Self::Text(text) => text.parse().map_err(|error| failure(format!("{error}"))),
        }
    }
}

impl RowInput {
    fn to_item(&self) -> Result<BudgetListItem, Box<HelperError>> {
        Ok(BudgetListItem {
            budget_id: self.budget_id.clone(),
            max_budget: self.max_budget,
            soft_budget: self.soft_budget,
            tpm_limit: self.tpm_limit.clone().map(BigInt::into_i64).transpose()?,
            rpm_limit: self.rpm_limit.clone().map(BigInt::into_i64).transpose()?,
            tpd_limit: self.tpd_limit.clone().map(BigInt::into_i64).transpose()?,
            budget_duration: self.budget_duration.clone(),
            budget_reset_at: self
                .budget_reset_at
                .as_deref()
                .map(|raw| NaiveDateTime::parse_from_str(raw, TIMESTAMP))
                .transpose()
                .map_err(|error| failure(format!("{error}")))?,
            created_at: NaiveDateTime::parse_from_str(&self.created_at, TIMESTAMP)
                .map_err(|error| failure(format!("{error}")))?,
            updated_at: NaiveDateTime::parse_from_str(&self.updated_at, TIMESTAMP)
                .map_err(|error| failure(format!("{error}")))?,
        })
    }
}

struct ReplayStore {
    total: u64,
    rows: Vec<BudgetListItem>,
    fail: bool,
}

#[async_trait]
impl BudgetListStore for ReplayStore {
    async fn count(&self, _where_: &[Predicate]) -> Result<u64, BudgetListError> {
        if self.fail {
            return Err(BudgetListError::Unrepresentable);
        }
        Ok(self.total)
    }

    async fn find_many(&self, _plan: &QueryPlan) -> Result<Vec<BudgetListItem>, BudgetListError> {
        if self.fail {
            return Err(BudgetListError::Unrepresentable);
        }
        Ok(self.rows.clone())
    }
}

fn replay_store(input: &Input) -> Result<Arc<dyn BudgetListStore>, Box<HelperError>> {
    let rows = input
        .rows
        .iter()
        .map(RowInput::to_item)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Arc::new(ReplayStore {
        total: input.total,
        rows,
        fail: input.fail,
    }))
}

fn state_for(input: &Input) -> Result<BudgetListState, Box<HelperError>> {
    let store = if input.database {
        Some(replay_store(input)?)
    } else {
        None
    };
    Ok(BudgetListState { store })
}

// the key the Python helper's dependency override builds: only user_role, as B052 reads it off a key
fn auth_context(role: Option<&str>) -> Result<AuthContext, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(role_name) = role {
        fields.insert(
            "user_role".to_owned(),
            JsonData::String(role_name.to_owned()),
        );
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| failure(error.to_string()))?;
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    principal.source_key = SourceKey(Some(key));
    Ok(AuthContext { principal })
}

fn request_for(input: &Input) -> Result<Request<Body>, Box<HelperError>> {
    let uri = if input.query.is_empty() {
        BUDGETS_PATH.to_owned()
    } else {
        format!("{BUDGETS_PATH}?{}", input.query)
    };
    Request::builder()
        .method("GET")
        .uri(uri)
        .extension(auth_context(input.caller_role.as_deref())?)
        .body(Body::empty())
        .map_err(|error| failure(error.to_string()))
}

async fn answer(input: &Input) -> HelperResult {
    let app = router(state_for(input)?);
    let response = app
        .oneshot(request_for(input)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    if (200..300).contains(&status) {
        return Ok(json!({
            "status": status,
            "content_type": content_type,
            "problem": Value::Null,
            "body": body,
        }));
    }
    let problem: ProblemDetail =
        serde_json::from_value(body).map_err(|error| failure(error.to_string()))?;
    Ok(json!({
        "status": status,
        "content_type": content_type,
        "problem": {
            "type": problem.r#type,
            "status": problem.status,
            "allowed": problem.allowed,
        },
        "body": Value::Null,
    }))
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
