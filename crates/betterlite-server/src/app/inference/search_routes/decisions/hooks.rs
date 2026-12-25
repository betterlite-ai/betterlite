use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionHooks, DispatchAnswer, ResponseHeadersInput, SuccessHookInput,
};
use tokio_util::task::TaskTracker;

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::take_hidden_params;
use crate::auth::auth_headers::lowercased_headers;
use crate::failure_hook::ports::RequestStatus;
use crate::proxy_logging::state::ProxyLogging;
// ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as header_hook;
use crate::proxy_logging::state::route_hooks::{post_call_success_hook, update_request_status};
use crate::routes::chat::call_hooks::overlay;

// B8394's post-call hooks and B8395's status write over the proxy's ProxyLogging
pub(super) struct DecisionLogging {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) tasks: TaskTracker,
}

#[async_trait]
impl DecisionHooks for DecisionLogging {
    // LiteLLM schedules the write with asyncio.create_task and answers without waiting for it
    fn update_request_status(&self, call_id: &str, status: RequestStatus) {
        let logging = Arc::clone(&self.logging);
        let call_id = call_id.to_owned();
        drop(self.tasks.spawn(async move {
            update_request_status(&logging, &call_id, status).await;
        }));
    }

    async fn post_call_success_hook(
        &self,
        input: SuccessHookInput<'_>,
    ) -> Result<DispatchAnswer, DecisionsRouteError> {
        let mut data: JsonMap = converted(&*input.data)?;
        let sent: JsonValue = converted(&input.answer.response)?;
        let replaced = post_call_success_hook(&self.logging, &mut data, input.key, sent).await?;
        *input.data = converted(&data)?;
        let mut response: Json = converted(&replaced)?;
        // get_hidden_params_dict reads the replaced response, so a hook that swaps it in also swaps its hidden params
        let hidden_params = if let Json::Object(fields) = &mut response {
            converted(take_hidden_params(fields))?
        } else {
            JsonMap::new()
        };
        Ok(DispatchAnswer {
            response,
            hidden_params,
            logging: input.answer.logging.clone(),
        })
    }

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_response_headers_hook(&self, input: ResponseHeadersInput<'_>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        match (
            converted::<_, JsonMap>(input.data),
            converted::<_, JsonValue>(input.response),
        ) {
            (Ok(data), Ok(response)) => {
                let request_headers = lowercased_headers(input.request_headers);
                let added = header_hook(
                    &self.logging,
                    &data,
                    input.key,
                    &response,
                    Some(&request_headers),
                )
                .await;
                overlay(&mut headers, added);
            }
            (Err(class), _) | (_, Err(class)) => {
                let error = class_message(&class);
                tracing::warn!(%error, "the response headers hook got no JSON to read");
            }
        }
        headers
    }
}
