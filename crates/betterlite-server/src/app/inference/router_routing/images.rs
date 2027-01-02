use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};

use super::failure::{class_failure, generic_failure};
use super::user_config::user_config_router;
use super::{AgentRoute, RouterRouting, RouterTarget, SPECIFIC_DEPLOYMENT, routed};
use crate::api::image_routes::ImageState;
use crate::api::image_routes::operations::generation_defaults;
use crate::api::image_routes::provider::{GENERATE, ImageProvider, RAW_PROMPT};
use crate::api::image_routes::success::Logging;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_calls::image_executors::ImageExecutor;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::router_views::RouterViews;
use crate::state::ServerState;

struct Direct {
    route_type: &'static str,
    images: Arc<ImageExecutor>,
    provider: ImageProvider,
}

#[async_trait]
impl MessagesDispatch for Direct {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Logging>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let request = GenericRequest {
            call_type: self.route_type.to_owned(),
            args: converted(data).map_err(|error| class_failure(&error))?,
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: None,
        };
        let outcome = self
            .images
            .run(&request, Some(&self.provider))
            .await
            .map_err(generic_failure)?;
        routed(outcome)
    }
}

pub(crate) fn steps(
    state: &ImageState,
    server: &Arc<ServerState>,
    calls: &RouterCalls,
    auth: &UserAPIKeyAuth,
    route_type: &'static str,
) -> MessagesCallSteps {
    let user_config = user_config_router(server, Some(Arc::new(auth.clone())));
    let dispatch: Arc<dyn MessagesDispatch> = Arc::new(Direct {
        route_type,
        images: Arc::clone(&calls.images),
        provider: ImageProvider {
            calls: Arc::clone(&state.calls),
            dispatch: Arc::clone(&state.dispatch),
            server: Arc::downgrade(server),
        },
    });
    let parts = MessagesCallParts {
        dispatch: Arc::clone(&dispatch),
        routing: image_routing(route_type, server, calls, auth, dispatch),
        read_through: server.model_read_through.read_through.clone(),
        mock: server.config.sections.mock_testing_params,
        user_model: server.shared.cli.user_model.clone(),
        user_config,
    };
    MessagesCallSteps::new(route_type, parts)
}

pub(crate) fn image_routing(
    route_type: &'static str,
    server: &ServerState,
    calls: &RouterCalls,
    auth: &UserAPIKeyAuth,
    bridge: Arc<dyn MessagesDispatch>,
) -> Option<Arc<dyn MessagesRouting>> {
    server.shared.router.get()?;
    let target = if route_type == GENERATE {
        RouterTarget::Generation(
            Arc::clone(&calls.single),
            Arc::clone(&calls.completion.settings),
        )
    } else {
        RouterTarget::Generic(Arc::clone(&calls.generic))
    };
    Some(Arc::new(RouterRouting {
        route_type,
        views: RouterViews {
            handle: Arc::clone(&server.shared.router),
        },
        target,
        completion: None,
        agents: Some(AgentRoute {
            services: server.jwt_team_authorization.agents.clone(),
            key: Some(auth.clone()),
            bridge,
        }),
        single: None,
    }))
}

pub(super) async fn generation(
    single: &RouterSingleCalls,
    settings: &RouterSettings,
    mut request: RequestMap,
    scope: &AttemptScope,
) -> Result<GenericOutcome, GenericError> {
    let model = text_of(&request, "model").unwrap_or_default();
    if matches!(request.get(SPECIFIC_DEPLOYMENT), Some(Json::Bool(true))) {
        request.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Text(model.clone()));
    }
    // RouterSingleCalls binds a string. Keep an explicit null for the SDK body that overrides it.
    let prompt = text_of(&request, "prompt").unwrap_or_default();
    if let Some(value) = request.shift_remove("prompt")
        && !matches!(value, Json::Text(_))
    {
        request.insert(RAW_PROMPT.to_owned(), value);
    }
    // A caller's values precede router defaults, which in turn precede the selected deployment.
    generation_defaults(&mut request, &settings.default_litellm_params);
    let call = AsyncCall::ImageGeneration(&prompt);
    match single.async_call(&model, call, request, scope).await? {
        AsyncAnswer::Response(body) => Ok(GenericOutcome::Json(*body)),
        AsyncAnswer::Stream(_) => Err(GenericError::from(plain_error(
            "image generation returned a stream",
        ))),
    }
}
