use std::collections::HashSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::parse_deployment;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json as ModelJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_catalog_lookup::alias::{AliasTarget, from_config};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{RouterError, Selection};
use betterlite_vertex::model_policy::partners::is_vertex_partner_model;
use betterlite_vertex::studio_identity::{AuthValue, Headers};
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use super::local_count::count_local;
use super::provider_counter::{ProviderChoice, SelectedDeployment, provider_token_counter};
use super::token_counter as route_token_counter;
use super::{TokenCountRequest, TokenCountResponse, UtilityRouteError, error_response, internal};
use crate::app::inference::router_calls::realtime_executors::credential_order::load_credentials;
use crate::app::inference::router_routing::realtime::request_calls;
use crate::state::ServerState;

const DISABLED_MESSAGE: &str = "Token counting is disabled and no provider API result available";

// LiteLLM's proxy_server.token_counter after the request validation: deployment, provider attempt, local count
pub(super) async fn token_counter(
    state: &ServerState,
    request: &TokenCountRequest,
    call_endpoint: bool,
) -> Result<TokenCountResponse, UtilityRouteError> {
    let picked = select(state, &request.model)
        .await
        .inspect_err(selection_error)
        .ok();
    let mut model_to_use = picked
        .as_ref()
        .and_then(|held| held.litellm_model_name.clone())
        .unwrap_or_else(|| request.model.clone());
    if call_endpoint
        && let Some(deployment) = picked
        && let Some(answer) = provider_answer(state, deployment, request, &mut model_to_use).await?
    {
        return Ok(answer);
    }
    if state.config.sections.token_counting.disable_token_counter {
        return Err(UtilityRouteError::count_error(
            "token_counting_disabled",
            503,
            String::from(DISABLED_MESSAGE),
        ));
    }
    let counted = count_local(state, &model_to_use, request).await?;
    Ok(TokenCountResponse {
        total_tokens: i64::try_from(counted.total_tokens).unwrap_or(i64::MAX),
        request_model: request.model.clone(),
        model_used: model_to_use,
        tokenizer_type: counted.tokenizer_type.to_owned(),
        original_response: None,
        error: false,
        error_message: None,
        status_code: None,
    })
}

// _try_provider_token_count: the provider answers only when it says it counts, and an error result falls through
async fn provider_answer(
    state: &ServerState,
    picked: Picked,
    request: &TokenCountRequest,
    model_to_use: &mut String,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let (deployment, choice) = picked.counter(state)?;
    if let Some(model) = choice.model {
        *model_to_use = model;
    }
    let Some(counter) = &choice.counter else {
        return Ok(None);
    };
    if !counter.should_use(choice.provider.as_deref()) {
        return Ok(None);
    }
    let pending = deployment.count(state, counter, model_to_use, request);
    let Some(answer) = Box::pin(pending).await? else {
        return Ok(None);
    };
    if !answer.error {
        return Ok(Some(answer));
    }
    if state.config.sections.token_counting.disable_token_counter {
        let status = answer.status_code.unwrap_or(500);
        let message = answer
            .error_message
            .unwrap_or_else(|| String::from("Token counting failed"));
        return Err(UtilityRouteError::count_error(
            "token_counting_error",
            status,
            message,
        ));
    }
    tracing::warn!(
        status = answer.status_code,
        "Provider token counting failed; falling back to the local tokenizer"
    );
    Ok(None)
}

#[derive(Serialize)]
pub(super) struct Picked {
    model_name: String,
    litellm_params: JsonObject,
    model_info: JsonObject,
    #[serde(skip)]
    litellm_model_name: Option<String>,
}

fn selection_error(error: &RouterError) {
    tracing::error!(
        %error,
        "litellm.proxy.proxy_server.token_counter(): Exception occured while getting deployment"
    );
}

pub(super) async fn select(state: &ServerState, model: &str) -> Result<Picked, RouterError> {
    if state.shared.router.get().is_none() {
        return Err(RouterError::from("no router"));
    }
    let calls = state.shared.router_calls.get().ok_or("no router calls")?;
    let request = RequestMap::new();
    let selection = Selection(model, &ModelJson::Null, None, &request, None, None);
    let mut row = calls.completion.parts.routing.select(&selection).await?;
    load_credentials(state, &mut row.litellm_params);
    let full = text(&row.litellm_params, "model").unwrap_or_default();
    let cut = full.split_once('/').map_or(full, |(_provider, rest)| rest);
    let litellm_model_name = (!cut.is_empty()).then(|| cut.to_owned());
    Ok(Picked {
        model_name: row.model_name,
        litellm_params: row.litellm_params,
        model_info: row.model_info,
        litellm_model_name,
    })
}

impl Picked {
    pub(super) fn counter(
        &self,
        state: &ServerState,
    ) -> Result<(SelectedDeployment<'_>, ProviderChoice), UtilityRouteError> {
        let source =
            SecretString::from(serde_json::to_string(self).map_err(|error| internal(&error))?);
        let row = parse_deployment(source.expose_secret(), &state.shared.environment)
            .map_err(|error| internal(&error))?;
        let mut selected = SelectedDeployment {
            row,
            params: &self.litellm_params,
            gemini_api_key: None,
            repeated: Vec::new(),
        };
        let mut choice = provider_token_counter(state, &selected);
        let partner = choice.model.as_deref().is_some_and(is_vertex_partner_model);
        if let Some(settings) = choice.vertex_settings() {
            self.apply_vertex(settings, partner)?;
        }
        if choice.provider.as_deref() == Some("gemini")
            && selected.row.litellm_params.api_key.is_none()
        {
            selected.gemini_api_key = self.gemini_auth(&mut selected.repeated)?;
        }
        Ok((selected, choice))
    }

    fn gemini_auth(
        &self,
        repeated: &mut Vec<(HeaderName, HeaderValue)>,
    ) -> Result<Option<AuthValue>, UtilityRouteError> {
        let fields = match self.credential("gemini_api_key")? {
            None => return Ok(None),
            Some(Credential::Text(key)) => {
                return Ok(Some(AuthValue::Key(SecretString::from(key))));
            }
            Some(Credential::Object(fields)) => fields,
        };
        let mut headers = Headers::new();
        // Studio supplies Content-Type first. Only the exact spelling replaces its default.
        let mut seen = HashSet::from([CONTENT_TYPE]);
        for (name, value) in fields {
            let ModelJson::Text(text) = value else {
                return Err(internal(&"gemini_api_key header values must be strings"));
            };
            let header = HeaderName::try_from(name)
                .map_err(|error| internal(&format!("gemini_api_key: {error}")))?;
            if name == "Content-Type" || seen.insert(header.clone()) {
                headers.insert(name.clone(), SecretString::from(text.clone()));
            } else {
                let mut extra = HeaderValue::try_from(text)
                    .map_err(|error| internal(&format!("gemini_api_key: {error}")))?;
                extra.set_sensitive(true);
                repeated.push((header, extra));
            }
        }
        Ok(Some(AuthValue::Headers(headers)))
    }

    fn apply_vertex(
        &self,
        settings: &mut VertexSettings,
        partner: bool,
    ) -> Result<(), UtilityRouteError> {
        let field = |key| text(&self.litellm_params, key).filter(|value| !value.is_empty());
        if let Some(project) = field("vertex_project").or_else(|| field("vertex_ai_project")) {
            settings.project = Some(project.to_owned());
        }
        let location = field("vertex_count_tokens_location")
            .filter(|_| partner)
            .or_else(|| field("vertex_location"))
            .or_else(|| field("vertex_ai_location"));
        if let Some(region) = location {
            settings.location = Some(region.to_owned());
        }
        for name in ["vertex_credentials", "vertex_ai_credentials"] {
            let encoded = match self.credential(name)? {
                None | Some(Credential::Text("")) => continue,
                Some(Credential::Text(value)) => value.to_owned(),
                Some(Credential::Object(document)) => {
                    serde_json::to_string(document).map_err(|error| internal(&error))?
                }
            };
            let credentials =
                ConfiguredCredentials::from_text(encoded).map_err(|error| internal(&error))?;
            settings.credentials = Some(credentials);
            break;
        }
        Ok(())
    }

    fn credential(&self, name: &str) -> Result<Option<Credential<'_>>, UtilityRouteError> {
        match self.litellm_params.get(name) {
            None | Some(ModelJson::Null) => Ok(None),
            Some(ModelJson::Text(text)) => Ok(Some(Credential::Text(text))),
            Some(ModelJson::Object(fields)) => Ok(Some(Credential::Object(fields))),
            Some(ModelJson::Bool(_) | ModelJson::Number(_) | ModelJson::List(_)) => {
                Err(internal(&format!("{name} must be a string or object")))
            }
        }
    }
}

enum Credential<'params> {
    Text(&'params str),
    Object(&'params JsonObject),
}

// model_group_alias answers the group a name stands for, as LiteLLM's router does before listing
pub(super) fn resolve_group(config: &Config, model: &str) -> String {
    let aliases = from_config(&config.sections.deployment_catalog.model_group_alias);
    let target = aliases.get(model).and_then(AliasTarget::resolved);
    target.unwrap_or(model).to_owned()
}

#[derive(Deserialize)]
pub(super) struct TokenCounterQuery {
    #[serde(default)]
    call_endpoint: Option<String>,
}

// FastAPI's bool conversion accepts any case and the numbers 0 and 1
fn call_endpoint_flag(value: Option<&str>) -> bool {
    value.is_some_and(|text| {
        // ast-grep-ignore: no-python-habits - FastAPI's bool query conversion takes t, y, f and n, which betterlite_env::flag rejects, and this is query text rather than an env var
        matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "on" | "yes" | "t" | "y"
        )
    })
}

pub(super) async fn token_counter_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<TokenCounterQuery>,
    Json(body): Json<TokenCountRequest>,
) -> Response {
    if state.shared.router.get().is_some()
        && state.shared.router_calls.get().is_none()
        && let Err(error) = request_calls(&state).await
    {
        selection_error(&RouterError::from(error.to_string()));
    }
    let call_endpoint = call_endpoint_flag(query.call_endpoint.as_deref());
    match route_token_counter(&state, &body, call_endpoint).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error_response(error),
    }
}
