mod cancel;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use super::raised::Raised;
use crate::api::fine_tuning_routes::ports::{
    TuningError, TuningHooks, TuningJob, caught, hook_error,
};
use crate::api::proxy_endpoint_support::CaughtException;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::route_hooks::{
    post_call_failure_hook, post_call_success_hook, update_request_status,
};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};

// proxy_logging_obj's hooks around one fine-tuning call, the same for the create, retrieve, list and cancel routes
pub struct RouteHooks {
    pub logging: Arc<ProxyLogging>,
    // the server's tracker, where asyncio.create_task(update_request_status(...)) runs
    pub tasks: TaskTracker,
}

impl RouteHooks {
    // post_call_failure_hook sees the exception the route caught, before handle_exception_on_proxy logs it once for the reply; what the hook answers changes nothing
    async fn failed(&self, data: &JsonMap, auth: &UserAPIKeyAuth, caught: CaughtException<'_>) {
        let error = match caught {
            CaughtException::Http(failure) => ProxyHookError::Http {
                status: failure.status_code,
                detail: failure.detail,
            },
            CaughtException::Proxy(exception) => ProxyHookError::Proxy(Box::new(exception)),
            CaughtException::Failure(facts) => ProxyHookError::Other(facts.message.to_owned()),
        };
        let mut request_data = data.clone();
        // user_api_key_dict.request_route: an HTTPException or ProxyException reaches the proxy-only failure logging only on an llm api route
        let request_route = request_identity(&mut auth.clone()).route.take();
        let call = FailureCall {
            request_data: &mut request_data,
            error: &error,
            auth,
            key: FailureKey {
                request_route,
                team_id: team_id(auth).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: None,
            traceback: None,
            logging: None,
        };
        let _replacement = post_call_failure_hook(&self.logging, call).await;
    }

    // asyncio.create_task: the answer does not wait for the status write
    fn succeeded(&self, call_id: &str) {
        let logging = Arc::clone(&self.logging);
        let id = call_id.to_owned();
        drop(self.tasks.spawn(async move {
            update_request_status(&logging, &id, RequestStatus::Success).await;
        }));
    }
}

#[async_trait]
impl TuningHooks for RouteHooks {
    // post_call_success_hook over the job; the route keeps the answer only when isinstance(_response, LiteLLMFineTuningJob), with the job's own hidden params
    async fn success(
        &self,
        data: &mut JsonMap,
        auth: &UserAPIKeyAuth,
        job: &TuningJob,
    ) -> Result<Option<TuningJob>, TuningError> {
        let response = serde_json::to_value(&job.job).map_err(Raised::from)?;
        let answered = post_call_success_hook(&self.logging, data, auth, response)
            .await
            .map_err(hook_error)?;
        // the job decodes from a map: the workspace's arbitrary_precision breaks its untagged numbers when read from text
        let decoded = serde_json::from_value::<FineTuneJob>(answered).ok();
        Ok(decoded.map(|replacement| TuningJob {
            job: replacement,
            hidden: job.hidden.clone(),
        }))
    }

    async fn failure(&self, data: &JsonMap, auth: &UserAPIKeyAuth, error: &TuningError) {
        self.failed(data, auth, caught(error)).await;
    }

    fn success_status(&self, call_id: &str) {
        self.succeeded(call_id);
    }
}
