use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionHooks, DispatchAnswer, ResponseHeadersInput, SuccessHookInput,
};
use tokio_util::task::TaskTracker;

use super::{hidden_params, transcoded};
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
        let mut data: JsonMap = transcoded(&*input.data)?;
        let sent: JsonValue = transcoded(&input.answer.response)?;
        let replaced = post_call_success_hook(&self.logging, &mut data, input.key, sent).await?;
        *input.data = transcoded(&data)?;
        let response: Json = transcoded(&replaced)?;
        Ok(DispatchAnswer {
            hidden_params: hidden_params(&response)?,
            response,
            logging: input.answer.logging.clone(),
        })
    }

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_response_headers_hook(&self, input: ResponseHeadersInput<'_>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        match (
            transcoded::<_, JsonMap>(input.data),
            transcoded::<_, JsonValue>(input.response),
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
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(%error, "the response headers hook got no JSON to read");
            }
        }
        headers
    }
}
