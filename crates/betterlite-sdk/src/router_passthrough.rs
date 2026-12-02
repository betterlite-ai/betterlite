mod args;
mod executor;
mod keys;
mod logging;
mod route;
mod wire;

mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use betterlite_core::api::passthrough_call::ports::PassthroughPorts;
use betterlite_core::api::passthrough_call::{
    PassthroughCallArgs, PassthroughCallError, PassthroughReply, PassthroughRouterCalls,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::Json;

use self::executor::{PassthroughExecutor, SdkPassthroughCall};
use crate::router_call_contract::{GenericCallExecutor, GenericRequest};
use crate::router_generic::{CUSTOM_LLM_PROVIDER, PASSTHROUGH_ON_NO_DEPLOYMENT, RouterGeneric};

pub const ALLM_PASSTHROUGH_ROUTE: &str = "allm_passthrough_route";

// the status an internal refusal reports when the router raised no typed error
const INTERNAL_STATUS: u16 = 500;

// The generic engine's entry to Router.allm_passthrough_route, with B8690's typed arguments
pub struct RouterPassthroughCalls {
    pub generic: Arc<RouterGeneric>,
}

impl PassthroughRouterCalls for RouterPassthroughCalls {
    fn allm_passthrough_route(
        &self,
        args: PassthroughCallArgs,
    ) -> impl Future<Output = Result<PassthroughReply, PassthroughCallError>> + Send {
        async move {
            let request = wire::passthrough_request(args)?;
            route_passthrough_call(&self.generic, request).await
        }
    }
}

// factory_function's allm_passthrough_route branch: the caller's provider is dropped, its client kept, and a model with no deployment still goes out once
pub async fn route_passthrough_call(
    generic: &RouterGeneric,
    request: GenericRequest,
) -> Result<PassthroughReply, PassthroughCallError> {
    let GenericRequest {
        call_type,
        mut args,
    } = request;
    args.shift_remove(CUSTOM_LLM_PROVIDER);
    args.insert(String::from(PASSTHROUGH_ON_NO_DEPLOYMENT), Json::Bool(true));
    let answer = generic
        .generic_call(GenericRequest { call_type, args })
        .await;
    route::passthrough_answer(answer)
}

// The one executor RouterGeneric registers for the passthrough call type
pub fn passthrough_executors(
    http: ProxiedClient,
    environment: BTreeMap<String, String>,
    ports: PassthroughPorts,
    success: Option<Arc<OwnedSuccessHandler>>,
) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(PassthroughExecutor {
        call: Arc::new(SdkPassthroughCall),
        http,
        environment,
        ports,
        success,
    });
    vec![(String::from(ALLM_PASSTHROUGH_ROUTE), executor)]
}
