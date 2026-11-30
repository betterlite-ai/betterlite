use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use betterlite_auth::auth_errors::conversion::{budget_details_exception, other_message_exception};
use betterlite_auth::auth_model_budgets::request_views::ModelRewrite as _;
use betterlite_auth::key_context::assemble::{AssembleInput, assemble};
use betterlite_auth::key_context::end_user::{
    EndUserEnrichment, EndUserSource, lookup_end_user_and_budget,
};
use betterlite_auth::key_context::model_access::{
    FallbackRouteProbe, KeyModelAuthorizer, ModelAccess, ModelNameRules, RequestModelSource,
    enforce_model_access,
};
use betterlite_auth::key_context::service::{AuthServiceEvent, AuthServiceSink};
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::request_body_safety::DEFAULT_MAX_FALLBACKS;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset, Utc};
use secrecy::SecretString;

use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::auth_model_budgets::SharedViews;
use crate::auth::auth_model_budgets::body_views::BodyViews;
use crate::auth::request_body_safety::request_object;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

pub mod errors;
mod tests;

use errors::model_exception;

// The dict _return_user_api_key_auth_obj validates, before the token exists.
pub struct AssembledAuth {
    pub user: Option<LiteLLMUserTable>,
    pub api_key: SecretString,
    pub parent_otel_span: Option<ParentOtelSpan>,
    pub valid_token_dict: BTreeMap<String, JsonData>,
    pub explicit_role: Option<UserRole>,
}

// what the auth service resolved before this stage: the key's dict and the collaborators the checks read
pub struct KeyContextRule {
    pub auth: Option<AssembledAuth>,
    pub end_user: Option<Arc<dyn EndUserSource>>,
    pub names: Option<Arc<dyn ModelNameRules>>,
    pub models: Option<Arc<dyn RequestModelSource>>,
    pub authorizer: Option<Arc<dyn KeyModelAuthorizer>>,
    pub probe: Option<Arc<dyn FallbackRouteProbe>>,
    pub service: Option<Arc<dyn AuthServiceSink>>,
    pub clock: Option<Arc<dyn SuccessClock>>,
    pub applied: Mutex<Option<UserAPIKeyAuth>>,
}

impl Default for KeyContextRule {
    fn default() -> Self {
        Self {
            auth: None,
            end_user: None,
            names: None,
            models: None,
            authorizer: None,
            probe: None,
            service: None,
            clock: None,
            applied: Mutex::new(None),
        }
    }
}

impl fmt::Debug for KeyContextRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyContextRule")
            .field("has_auth", &self.auth.is_some())
            .field("has_end_user", &self.end_user.is_some())
            .field("has_names", &self.names.is_some())
            .field("has_models", &self.models.is_some())
            .field("has_authorizer", &self.authorizer.is_some())
            .field("has_probe", &self.probe.is_some())
            .field("has_service", &self.service.is_some())
            .field("has_clock", &self.clock.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct KeyContextStageInput {
    pub context: AuthContext,
    pub rule: Arc<KeyContextRule>,
    pub route: String,
    pub start_time: DateTime<FixedOffset>,
    pub max_end_user_budget_id: Option<String>,
    pub max_fallbacks: i64,
    pub content_type: Option<String>,
    pub body: Option<Bytes>,
    pub views: SharedViews,
}

// the authentication service inserts the rule once it resolved the caller's key; without one the stage is inert
pub(crate) fn rule_for_request(request: &Request<Body>) -> Arc<KeyContextRule> {
    request
        .extensions()
        .get::<Arc<KeyContextRule>>()
        .map_or_else(|| Arc::new(KeyContextRule::default()), Arc::clone)
}

// a router mounted without the proxy state reads the pinned defaults
fn settings_for_request(request: &Request<Body>) -> (Option<String>, i64) {
    request.extensions().get::<Arc<ServerState>>().map_or_else(
        || (None, DEFAULT_MAX_FALLBACKS),
        |state| {
            (
                state.key_context.max_end_user_budget_id.clone(),
                state.key_context.max_fallbacks,
            )
        },
    )
}

pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let (max_end_user_budget_id, max_fallbacks) = settings_for_request(request);
    Ok(StageInput::KeyContext(Box::new(KeyContextStageInput {
        context,
        rule: rule_for_request(request),
        route: request.uri().path().to_owned(),
        start_time: Utc::now().fixed_offset(),
        max_end_user_budget_id,
        max_fallbacks,
        content_type: request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        body: body.cloned(),
        views: request
            .extensions()
            .get::<SharedViews>()
            .cloned()
            .unwrap_or_default(),
    })))
}

pub(crate) async fn prefetched(
    stage: Box<KeyContextStageInput>,
) -> Result<StageInput, StageFailure> {
    prefetch(&stage).await.map_err(StageFailure::KeyContext)?;
    Ok(StageInput::KeyContext(stage))
}

// _return_user_api_key_auth_obj, then the end-user lookup and the model enforcement its caller runs.
pub(crate) async fn prefetch(stage: &KeyContextStageInput) -> Result<(), Box<ProxyException>> {
    let rule = &stage.rule;
    let Some(assembled) = rule.auth.as_ref() else {
        return Ok(());
    };
    let clock = rule.clock.as_deref().unwrap_or(&SystemClock);
    let sink = rule.service.as_deref().unwrap_or(&NoServiceSink);
    let mut token = assemble(
        AssembleInput {
            user: assembled.user.as_ref(),
            api_key: &assembled.api_key,
            parent_otel_span: assembled.parent_otel_span.clone(),
            valid_token_dict: assembled.valid_token_dict.clone(),
            route: &stage.route,
            start_time: stage.start_time,
            explicit_role: assembled.explicit_role,
        },
        clock,
        sink,
    )
    .map_err(|error| Box::new(other_message_exception(&error.to_string())))?;
    // LiteLLM looks the end user up only when the token names one
    if token_view(&token).end_user_id.is_some() {
        enrich_end_user(stage, &mut token).await?;
    }
    enforce_models(stage, &mut token).await?;
    *rule.applied.lock().unwrap_or_else(PoisonError::into_inner) = Some(token);
    Ok(())
}

async fn enrich_end_user(
    stage: &KeyContextStageInput,
    token: &mut UserAPIKeyAuth,
) -> Result<(), Box<ProxyException>> {
    let Some(source) = stage.rule.end_user.as_deref() else {
        return Ok(());
    };
    lookup_end_user_and_budget(EndUserEnrichment {
        token,
        source,
        max_end_user_budget_id: stage.max_end_user_budget_id.as_deref(),
    })
    .await
    .map_err(|error| Box::new(budget_details_exception(&error.details)))?;
    Ok(())
}

// the body is the dict the request handler parses; a rewrite is handed downstream through the shared views
async fn enforce_models(
    stage: &KeyContextStageInput,
    token: &mut UserAPIKeyAuth,
) -> Result<(), Box<ProxyException>> {
    let rule = &stage.rule;
    let (Some(names), Some(models), Some(authorizer), Some(probe)) = (
        rule.names.as_deref(),
        rule.models.as_deref(),
        rule.authorizer.as_deref(),
        rule.probe.as_deref(),
    ) else {
        return Ok(());
    };
    let content_type = stage.content_type.as_deref().unwrap_or_default();
    let Some(mut request_data) = stage
        .body
        .as_ref()
        .and_then(|body| request_object(body, content_type))
    else {
        return Ok(());
    };
    let before = request_data.clone();
    enforce_model_access(ModelAccess {
        token: &*token,
        request_data: &mut request_data,
        max_fallbacks: stage.max_fallbacks,
        names,
        models,
        authorizer,
        probe,
    })
    .await
    .map_err(|error| Box::new(model_exception(&error)))?;
    if request_data != before {
        record_rewrite(stage, &request_data);
    }
    Ok(())
}

fn record_rewrite(stage: &KeyContextStageInput, request_data: &JsonObject) {
    let Ok(bytes) = serde_json::to_vec(request_data) else {
        return;
    };
    let mut views = BodyViews::new(Some(&Bytes::from(bytes)), None);
    views.refresh_parsed_body();
    views.refresh_json_cache();
    if views.refresh_serialized_body().is_err() {
        return;
    }
    *stage.views.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(views);
}

struct SystemClock;

impl SuccessClock for SystemClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

// B012 owns the AUTH service logger; until it wires one the success hook has no delivery
struct NoServiceSink;

impl AuthServiceSink for NoServiceSink {
    fn emit(&self, _event: &AuthServiceEvent) {}
}
