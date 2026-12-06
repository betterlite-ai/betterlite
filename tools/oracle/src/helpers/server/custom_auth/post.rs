use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_ops::custom_auth::post::{PostChecks, PostPorts, run_post_custom_checks};
use chrono::Utc;
use serde::Serialize;
use tokio::runtime::Builder;

use super::fakes::{
    Access, EndUserBudget, EndUserModelLimiter, EndUsers, KeyBudget, Models, Projects, UserBudget,
    UserModelLimiter, Zero,
};
use super::{PostScript, TokenView};

const ROUTE: &str = "/v1/chat/completions";
const MINIMUM_CUSTOM_KEY_LENGTH: i64 = 16;
const END_USER_ID: &str = "eu-1";

pub(super) struct Episode {
    pub(super) script: PostScript,
    calls: Mutex<Vec<String>>,
    models: Mutex<Vec<String>>,
}

impl Episode {
    fn new(script: &PostScript) -> Self {
        Self {
            script: script.clone(),
            calls: Mutex::new(Vec::new()),
            models: Mutex::new(script.models.clone()),
        }
    }

    pub(super) fn push(&self, entry: String) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    pub(super) fn next_model(&self) -> Option<String> {
        let mut models = self.models.lock().unwrap_or_else(PoisonError::into_inner);
        if models.is_empty() {
            return None;
        }
        Some(models.remove(0))
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Serialize)]
struct PostAnswer {
    calls: Vec<String>,
    token: TokenView,
    raised: Option<RaisedView>,
}

#[derive(Serialize)]
struct RaisedView {
    #[serde(rename = "type")]
    error_type: String,
    code: String,
    param: Option<String>,
    message: String,
}

pub(super) fn answer(script: Option<&PostScript>) -> HelperResult {
    let owned = script.cloned().unwrap_or_default();
    let token = build_token(&owned)?;
    if !owned.post_enabled.0 {
        return Ok(serde_json::to_value(PostAnswer {
            calls: Vec::new(),
            token: token_view(&token)?,
            raised: None,
        })?);
    }
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .or_value_error()?;
    let answer = runtime.block_on(run(&owned, &token))?;
    Ok(serde_json::to_value(answer)?)
}

async fn run(script: &PostScript, token: &UserAPIKeyAuth) -> Result<PostAnswer, Box<HelperError>> {
    let episode = Arc::new(Episode::new(script));
    let end_users = EndUsers(Arc::clone(&episode));
    let end_user_budget = EndUserBudget(Arc::clone(&episode));
    let access = Access(Arc::clone(&episode));
    let models = Models(Arc::clone(&episode));
    let zero_cost = Zero(Arc::clone(&episode));
    let key_budget = KeyBudget(Arc::clone(&episode));
    let user_budget = UserBudget(Arc::clone(&episode));
    let user_model_budget = UserModelLimiter(Arc::clone(&episode));
    let end_user_model_budget = EndUserModelLimiter(Arc::clone(&episode));
    let projects = Projects(Arc::clone(&episode));
    let ports = PostPorts {
        end_users: &end_users,
        end_user_budget: &end_user_budget,
        access: &access,
        models: &models,
        zero_cost: &zero_cost,
        key_budget: &key_budget,
        user_budget: &user_budget,
        user_model_budget: &user_model_budget,
        end_user_model_budget: &end_user_model_budget,
        projects: &projects,
    };
    let checks = post_checks(script);
    let mut request_data = JsonObject::new();
    let outcome = Box::pin(run_post_custom_checks(
        token.clone(),
        &mut request_data,
        ROUTE,
        &checks,
        &ports,
    ))
    .await;
    settle(&episode, token, outcome)
}

fn post_checks(script: &PostScript) -> PostChecks<'_> {
    PostChecks {
        run_common_checks: script.run_common_checks.0,
        has_router: true,
        minimum_custom_key_length: MINIMUM_CUSTOM_KEY_LENGTH,
        max_end_user_budget_id: None,
        now: Utc::now().fixed_offset(),
    }
}

fn settle(
    episode: &Episode,
    token: &UserAPIKeyAuth,
    outcome: Result<UserAPIKeyAuth, Box<AuthFailure>>,
) -> Result<PostAnswer, Box<HelperError>> {
    let calls = episode.calls();
    let answer = match outcome {
        Ok(result) => PostAnswer {
            calls,
            token: token_view(&result)?,
            raised: None,
        },
        Err(failure) => PostAnswer {
            calls,
            token: token_view(token)?,
            raised: Some(raised_view(failure.as_ref())),
        },
    };
    Ok(answer)
}

fn build_token(script: &PostScript) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    principal_fields(script, &mut fields);
    budget_fields(script, &mut fields);
    project_fields(script, &mut fields);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn principal_fields(script: &PostScript, fields: &mut BTreeMap<String, JsonData>) {
    if let Some(token) = &script.token {
        fields.insert("token".to_owned(), JsonData::String(token.clone()));
    }
    if let Some(user_id) = &script.user_id {
        fields.insert("user_id".to_owned(), JsonData::String(user_id.clone()));
    }
    if script.end_user_id.0 {
        fields.insert(
            "end_user_id".to_owned(),
            JsonData::String(END_USER_ID.to_owned()),
        );
    }
    if let Some(expiry) = &script.expiry {
        fields.insert("expires".to_owned(), JsonData::String(expiry.clone()));
    }
}

fn budget_fields(script: &PostScript, fields: &mut BTreeMap<String, JsonData>) {
    if script.key_model_max_budget.0 {
        fields.insert("model_max_budget".to_owned(), model_budget(5.0));
    }
    if script.end_user_model_max_budget.0 {
        fields.insert("end_user_model_max_budget".to_owned(), model_budget(3.0));
    }
}

fn model_budget(limit: f64) -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "gpt-4".to_owned(),
        serde_json::Number::from_f64(limit).map_or(JsonData::Null, JsonData::Number),
    )]))
}

fn project_fields(script: &PostScript, fields: &mut BTreeMap<String, JsonData>) {
    let Some(project_id) = &script.project_id else {
        return;
    };
    fields.insert(
        "project_id".to_owned(),
        JsonData::String(project_id.clone()),
    );
    if script.start_metadata.0 {
        fields.insert(
            "project_metadata".to_owned(),
            JsonData::Object(BTreeMap::from([(
                "who".to_owned(),
                JsonData::String("keep".to_owned()),
            )])),
        );
        fields.insert(
            "project_alias".to_owned(),
            JsonData::String("old".to_owned()),
        );
    }
}

fn token_view(token: &UserAPIKeyAuth) -> Result<TokenView, Box<HelperError>> {
    let serialized: JsonData = serde_json::from_value(serde_json::to_value(token)?)?;
    Ok(TokenView {
        user_model_max_budget: field(&serialized, "user_model_max_budget"),
        project_metadata: field(&serialized, "project_metadata"),
        project_alias: field(&serialized, "project_alias"),
    })
}

fn field(serialized: &JsonData, name: &str) -> JsonData {
    match serialized {
        JsonData::Object(map) => map.get(name).cloned().unwrap_or(JsonData::Null),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => JsonData::Null,
    }
}

fn raised_view(failure: &AuthFailure) -> RaisedView {
    let exception = as_proxy_exception(failure).exception().clone();
    RaisedView {
        error_type: exception.error_type,
        code: exception.code,
        param: exception.param,
        message: exception.message,
    }
}
