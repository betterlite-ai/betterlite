use std::sync::{Arc, PoisonError};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive::PingSetting;

use self::answers::{detail_response, exception_response, internal_error, wrong_method_response};
use self::matching::{RegisteredEntry, RouteMatch, match_route};
use self::params::{request_auth, route_params};
use crate::pass_through_lifecycle::handler::PassThroughHandler;
use crate::passthrough::route_registration::SharedPassThroughRoutes;
use crate::passthrough_route_factory::ports::{Adapters, CompletionService, SseOpener};
use crate::passthrough_route_factory::{
    EndpointCall, FactoryParts, PassThroughEndpoint, PassThroughRouteParams, RouteFactoryDeps,
    UrlEndpoints, create_pass_through_route,
};

pub mod matching;

pub(crate) mod answers;
mod params;

mod tests;

// one endpoint function per request: B3615's factory over the server's handler and wire collaborators
pub(crate) trait ConfiguredRouteBuilder: Send + Sync {
    fn build(&self, params: PassThroughRouteParams) -> PassThroughEndpoint;
}

struct HandlerRouteBuilder {
    handler: Arc<PassThroughHandler>,
    completion: Arc<CompletionService>,
    adapters: Arc<dyn Adapters>,
    sse: Arc<dyn SseOpener>,
    ping_interval_seconds: Option<PingSetting>,
}

impl ConfiguredRouteBuilder for HandlerRouteBuilder {
    fn build(&self, params: PassThroughRouteParams) -> PassThroughEndpoint {
        create_pass_through_route(
            RouteFactoryDeps {
                handler: Arc::clone(&self.handler),
                parts: FactoryParts {
                    completion: Arc::clone(&self.completion),
                    adapters: Arc::clone(&self.adapters),
                    sse: Arc::clone(&self.sse),
                    ping_interval_seconds: self.ping_interval_seconds.clone(),
                },
            },
            params,
        )
    }
}

// the server has no adapter runtime to resolve a target into yet, so its configured endpoints take the URL branch
impl ConfiguredRouteBuilder for UrlEndpoints {
    fn build(&self, params: PassThroughRouteParams) -> PassThroughEndpoint {
        self.endpoint(params)
    }
}

// B8640's fallback state: the shared route handle B3616 and B8520 write, and the one handler
#[derive(Clone)]
pub struct ConfiguredDispatch {
    pub(crate) builder: Arc<dyn ConfiguredRouteBuilder>,
    pub(crate) routes: SharedPassThroughRoutes,
}

impl ConfiguredDispatch {
    #[must_use]
    pub fn new(
        handler: Arc<PassThroughHandler>,
        parts: FactoryParts,
        routes: SharedPassThroughRoutes,
    ) -> Self {
        let builder = HandlerRouteBuilder {
            handler,
            completion: parts.completion,
            adapters: parts.adapters,
            sse: parts.sse,
            ping_interval_seconds: parts.ping_interval_seconds,
        };
        Self {
            builder: Arc::new(builder),
            routes,
        }
    }
}

pub async fn configured_fallback(
    State(dispatch): State<ConfiguredDispatch>,
    request: Request,
) -> Response {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let matched = {
        let routes = dispatch
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match_route(&routes, &path, &method)
    };
    match matched {
        RouteMatch::Missing => detail_response(StatusCode::NOT_FOUND, "Not Found"),
        RouteMatch::WrongMethod { allow } => wrong_method_response(&allow),
        RouteMatch::Unregistered { endpoint } => {
            let detail = format!(
                "Pass-through endpoint {endpoint} not found. This could have been deleted or not yet added to the proxy."
            );
            detail_response(StatusCode::NOT_FOUND, &detail)
        }
        RouteMatch::UnregisteredMethod {
            method: requested_method,
            path: requested_path,
        } => {
            let detail = format!(
                "Method {requested_method} is not allowed for pass-through endpoint {requested_path}."
            );
            detail_response(StatusCode::METHOD_NOT_ALLOWED, &detail)
        }
        RouteMatch::Found { entry, subpath } => {
            dispatch_found(&dispatch, *entry, subpath.as_deref(), request).await
        }
    }
}

async fn dispatch_found(
    dispatch: &ConfiguredDispatch,
    entry: RegisteredEntry,
    subpath: Option<&str>,
    mut request: Request,
) -> Response {
    let resolved = match route_params(entry.metadata, entry.params, subpath.is_some()) {
        Ok(resolved) => resolved,
        Err(error) => return internal_error(&error),
    };
    let key = match request_auth(&request) {
        Ok(authenticated) => authenticated,
        Err(error) => return internal_error(&error),
    };
    let endpoint = dispatch.builder.build(resolved);
    let call = EndpointCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        auth: &key,
        subpath,
    };
    match endpoint.call(call).await {
        Ok(response) => response,
        Err(exception) => exception_response(&exception),
    }
}
