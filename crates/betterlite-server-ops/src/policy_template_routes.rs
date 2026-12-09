pub mod error;
pub mod model;
pub mod request;
pub mod stream;
pub mod validate;

mod calls;
mod enrich;
mod tests;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::post;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::competitor_enrich::settings::CompetitorSettings;

use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::keepalive_interval::PingSetting;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

use self::enrich::{EnrichResponse, enrich_body};
use self::error::EnrichError;
use self::model::CompetitorModelClient;
use self::request::{EnrichTemplateRequest, decode_enrich_request};
use self::validate::{ValidatedEnrichment, validate_enrichment_request};

const ENRICH_PATH: &str = "/policy/templates/enrich";
const STREAM_PATH: &str = "/policy/templates/enrich/stream";
const ENRICH_FUNCTION: &str = "enrich_policy_template";

#[derive(Clone)]
pub struct PolicyTemplateState<C> {
    pub client: C,
    pub settings: CompetitorSettings,
    pub ping_interval: Option<PingSetting>,
}

pub fn routes<C>(state: PolicyTemplateState<C>) -> Router
where
    C: CompetitorModelClient + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(ENRICH_PATH, post(enrich_handler::<C>))
        .route(STREAM_PATH, post(stream_handler::<C>))
        .with_state(state)
}

// LiteLLM binds the body before the handler runs, so a 422 never reaches the management wrapper
async fn enrich_handler<C>(
    State(state): State<PolicyTemplateState<C>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<EnrichResponse>, EnrichError>
where
    C: CompetitorModelClient + Clone + Send + Sync + 'static,
{
    let request = decode_enrich_request(&body, state.settings.max_competitor_names)?;
    let validated = validate_enrichment_request(&request, state.settings.max_competitor_names)?;
    Box::pin(wrapped_enrich(state, caller, request, validated))
        .await
        .map(Json)
}

async fn wrapped_enrich<C>(
    state: PolicyTemplateState<C>,
    caller: Option<Extension<AuthContext>>,
    request: EnrichTemplateRequest,
    validated: ValidatedEnrichment,
) -> Result<EnrichResponse, EnrichError>
where
    C: CompetitorModelClient + Clone + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let default_auth =
        default_management_auth(source_key.as_ref()).map_err(EnrichError::DefaultAuth)?;
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, &default_auth);
    let call = ManagementCall {
        function_name: ENRICH_FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<EnrichResponse, EnrichError, _, NoEffects, NoEffects, NoEffects>(
        call,
        deps,
        async move {
            enrich_body(&state, &request, &validated)
                .await
                .map_err(|error| ManagementFailure {
                    exception: error.facts(),
                    error,
                })
        },
    )
    .await
}

async fn stream_handler<C>(
    State(state): State<PolicyTemplateState<C>>,
    body: Bytes,
) -> Result<Response, EnrichError>
where
    C: CompetitorModelClient + Clone + Send + Sync + 'static,
{
    let request = decode_enrich_request(&body, state.settings.max_competitor_names)?;
    let validated = validate_enrichment_request(&request, state.settings.max_competitor_names)?;
    let ping_interval = state.ping_interval.clone();
    let events = stream::events(state, request, validated);
    Ok(stream::sse_response(events, ping_interval.as_ref()))
}
