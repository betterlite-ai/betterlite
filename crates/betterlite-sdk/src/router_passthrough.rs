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
use betterlite_logging::logging_state::correlation::CorrelationSettings;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::Json;

use self::executor::{PassthroughExecutor, SdkPassthroughCall};
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::router_call_contract::{GenericCallExecutor, GenericRequest};
use crate::router_generic::{CUSTOM_LLM_PROVIDER, PASSTHROUGH_ON_NO_DEPLOYMENT, RouterGeneric};

pub const ALLM_PASSTHROUGH_ROUTE: &str = "allm_passthrough_route";

// the status an internal refusal reports when the router raised no typed error
const INTERNAL_STATUS: u16 = 500;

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

// The logging dependencies function_setup gets from the wrapper: the correlation settings, the clock and the ids
pub struct PassthroughRuntime {
    pub correlation: CorrelationSettings,
    pub clock: Arc<dyn WrapperClock>,
    pub ids: Arc<dyn IdSource>,
}

pub fn passthrough_executors(
    http: ProxiedClient,
    environment: BTreeMap<String, String>,
    ports: PassthroughPorts,
    success: Option<Arc<OwnedSuccessHandler>>,
    runtime: PassthroughRuntime,
) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(PassthroughExecutor {
        call: Arc::new(SdkPassthroughCall),
        http,
        environment,
        ports,
        success,
        runtime,
    });
    vec![(String::from(ALLM_PASSTHROUGH_ROUTE), executor)]
}
