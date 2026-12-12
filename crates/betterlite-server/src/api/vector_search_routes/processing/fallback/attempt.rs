use async_trait::async_trait;
use betterlite_core::api::vector_store_search::error::{SdkRaise, failure};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource};
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_predicates::mock_testing::raise_mock_rate_limit;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure as RetryFailure,
};
use rand::Rng;

use super::{Call, Failure, ProviderFailure};
use crate::api::vector_search_routes::sdk::InvokeError;
use crate::pre_call::route_type::RouteType;

pub(super) struct Search<'call, 'request> {
    pub(super) call: &'call mut Call<'request>,
    pub(super) data: Object,
    pub(super) original: Option<Failure>,
}

pub(super) struct Attempt<'hop, 'call, 'request> {
    source: &'hop mut Search<'call, 'request>,
    model: &'hop str,
    params: JsonMap,
}

#[rustfmt::skip]
impl<'call, 'request> HopSource for Search<'call, 'request> {
    type Dispatch<'hop> = Attempt<'hop, 'call, 'request> where Self: 'hop;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        let mut params = hop.request.clone();
        params.shift_remove("metadata");
        params.shift_remove("litellm_metadata");
        Attempt { source: self, model: &hop.model_group, params }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        let router = self.call.router;
        let team = self.call.caller.team_id.as_deref();
        all_deployments(&router.catalog_snapshot(), model_group, team).len()
    }
}

#[async_trait]
impl AttemptDispatch for Attempt<'_, '_, '_> {
    type Response = Response;

    #[rustfmt::skip]
    async fn attempt<R>(&mut self, _request: AttemptRequest<'_>, random: &mut R) -> Result<Response, AttemptFailure>
    where R: Rng + Send {
        let mut data = self.source.data.clone();
        for (name, value) in &self.params {
            let field = match serde_json::to_value(value) { Ok(field) => field, Err(error) => return Err(self.failed(Failure::Invalid(error.to_string()))) };
            data.insert(name.clone(), field);
        }
        let answer = Box::pin(self.source.call.execute(data, RouteType::VectorStoreSearch, random)).await;
        match answer {
            Ok(Json::Object(body)) => Ok(Response::Object(body)),
            Ok(Json::Null | Json::Text(_) | Json::List(_) | Json::Number(_) | Json::Bool(_)) => {
                Err(self.failed(Failure::Provider(ProviderFailure::status(500, "invalid vector search response".to_owned()))))
            }
            Err(error) => Err(self.failed(error)),
        }
    }

    #[rustfmt::skip]
    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        let size = self.source.model_group_size(self.model);
        Ok(Availability {
            all_deployments: size, healthy_deployments: size,
            context_window_fallbacks: None, content_policy_fallbacks: None, regular_fallbacks: None,
        })
    }

    fn mock_rate_limit(&mut self, model_group: &str) -> Result<(), ErrorClass> {
        raise_mock_rate_limit(&mut self.params, Some(model_group), &[])
    }
}

impl Attempt<'_, '_, '_> {
    #[rustfmt::skip]
    fn failed(&mut self, error: Failure) -> AttemptFailure {
        // Keep the first wire error, including Retry-After, if every successor fails.
        if let Failure::Lookup(cause) = error {
            let first = ProviderFailure::status(400, cause.to_string());
            self.source.original.get_or_insert(Failure::Provider(first));
            return AttemptFailure::Routing(Box::new(RoutingError::Catalog(cause)));
        }
        let class = self.classify(&error);
        self.source.original.get_or_insert(error);
        AttemptFailure::Provider(Box::new(RetryFailure {
            error: class, deployment_id: None, deployment_num_retries: None, retry_after: None,
        }))
    }

    #[rustfmt::skip]
    fn classify(&self, error: &Failure) -> ErrorClass {
        let redactor = &self.source.call.state.server.executor.redactor;
        if let Failure::Invoke(raised) = error && let InvokeError::Sdk(source) = raised.as_ref()
            && let SdkRaise::Exception(details) = failure(source, redactor)
        {
            return dispatch(&DispatchInput::Raw(Box::new(RawException {
                model: self.model.to_owned(), custom_llm_provider: String::new(),
                error_str: details.message.clone(), status_code: Some(details.status),
                status_code_is_synthesized: false, message: Some(details.message),
                body: None, exception_type: details.class,
            })), redactor);
        }
        ErrorClass::Unclassified(Box::new(ErrorContext {
            message: "vector search could not be dispatched".to_owned(), model: Some(self.model.to_owned()),
            provider: None, max_retries: None, num_retries: Some(0), body_type: None, body_param: None, body_code: None,
        }))
    }
}
