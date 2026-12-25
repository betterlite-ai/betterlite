use super::error::PreviewError;
use crate::auto_router_access::{AutoRouterServices, authorize_member_router};
use betterlite_auth::auth_key_budgets::{
    Admission, effective_budgets, key_budget::virtual_key_max_budget_check,
};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::identity_grants::team_grants::team_json_columns;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_server_base::router_dependencies::{
    StrategyRouterDependencyRole as Role, dependencies::strategy_router_dependencies,
};
use betterlite_server_management::member_router_writes::{
    body::{CONFIG_FIELD, DEFAULT_MODEL_FIELD, text},
    caller::MemberRouterCaller,
    error::MemberRouterError,
};

fn params(config: &JsonObject) -> JsonObject {
    JsonObject::from_iter([
        (
            "model".to_owned(),
            Json::Text("auto_router/complexity_router".to_owned()),
        ),
        (CONFIG_FIELD.to_owned(), Json::Object(config.clone())),
    ])
}

pub fn scoped_actor(
    key: &UserAPIKeyAuth,
    team: &LiteLLMTeamTable,
) -> Result<(UserAPIKeyAuth, JsonObject), PreviewError> {
    let mut caller = MemberRouterCaller::read(key)?;
    let base = &team.fields.base;
    let org = base
        .organization_id
        .clone()
        .map_or(JsonData::Null, JsonData::String);
    caller.fields.insert("org_id".to_owned(), org);
    let aliases = team_json_columns(team).model_aliases.unwrap_or_default();
    let scoped = caller.scoped(team, &aliases)?;
    let mut fields = MemberRouterCaller::read(&scoped)?.fields;
    fields.retain(|_, value| !matches!(value, JsonData::Null));
    let actor: Json = serde_json::from_value(serde_json::to_value(fields)?)?;
    let metadata = JsonObject::from_iter([("user_api_key_auth".to_owned(), actor)]);
    let kwargs = JsonObject::from_iter([("metadata".to_owned(), Json::Object(metadata))]);
    Ok((scoped, kwargs))
}

pub async fn authorize_member(
    config: &JsonObject,
    default_model: Option<&str>,
    key: &UserAPIKeyAuth,
    team: &LiteLLMTeamTable,
    services: &AutoRouterServices<'_>,
) -> Result<UserAPIKeyAuth, PreviewError> {
    let (scoped, kwargs) = scoped_actor(key, team)?;
    let base = &team.fields.base;
    let info = JsonObject::from_iter([
        ("member_auto_router".to_owned(), Json::Bool(true)),
        ("team_id".to_owned(), Json::Text(base.team_id.clone())),
    ]);
    let mut parameters = params(config);
    if let Some(model) = default_model {
        parameters.insert(DEFAULT_MODEL_FIELD.to_owned(), Json::Text(model.to_owned()));
    }
    let deployment = JsonObject::from_iter([
        ("model_info".to_owned(), Json::Object(info)),
        ("litellm_params".to_owned(), Json::Object(parameters)),
    ]);
    authorize_member_router(Some(&deployment), &kwargs, services).await?;
    Ok(scoped)
}

// _models_this_test_can_call: the classifier, embedding and evaluation models a test spends on, never a tier's
#[must_use]
pub fn billable_models(config: &JsonObject) -> Vec<String> {
    let dependencies = strategy_router_dependencies(&params(config));
    let billed = dependencies.into_iter().filter(|dependency| {
        matches!(
            dependency.role,
            Role::Classifier | Role::Embedding | Role::Evaluation
        )
    });
    billed.map(|dependency| dependency.model_name).collect()
}

pub async fn authorize_calls(
    config: &JsonObject,
    key: &mut UserAPIKeyAuth,
    models: &ModelAccessContext<'_>,
    deps: &ResolvedDeps<'_>,
    budget: &Admission<'_>,
) -> Result<(), PreviewError> {
    for field in ["plugins", "classifier_plugin"] {
        if !matches!(config.get(field), None | Some(Json::Null)) {
            return Err(PreviewError::Plugin(field));
        }
    }
    let jev = text(config.get("classifier_type")) == Some("jev");
    let billed = billable_models(config);
    for model_name in &billed {
        let model = RequestedModels::One(model_name.clone());
        can_key_call_resolved_model(&model, key, models, deps)
            .await
            .map_err(MemberRouterError::Denied)?;
    }
    if jev || !billed.is_empty() {
        let budgets = effective_budgets(key, budget.now)?;
        virtual_key_max_budget_check(key, &budgets, budget).await?;
        if jev && key.request_quota_view().throttle_pct.is_some() {
            return Err(PreviewError::Throttled);
        }
    }
    Ok(())
}
