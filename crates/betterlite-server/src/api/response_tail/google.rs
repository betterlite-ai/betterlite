use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use futures_util::stream::BoxStream;

use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::chat_stream::CLIENT_MODEL_KEY;
use crate::app::inference::chat_stream::logging::{
    ChatRequestLogging, LoggedRequest, disconnect_cleanup,
};
use crate::app::inference::json_tail::{
    PipelineError, TailSource, hooked_headers, success_headers,
};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::StreamSource;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
use crate::stream_cleanup::ports::RequestLogging;

type Frames = BoxStream<'static, Result<Bytes, io::Error>>;

pub(crate) struct GoogleStream<'call> {
    pub(crate) state: &'call Arc<ServerState>,
    pub(crate) logging: Option<Arc<Mutex<LoggingState>>>,
    pub(crate) client_model: Option<&'call str>,
}

impl GoogleStream<'_> {
    fn request_logging(&self) -> Result<Arc<dyn RequestLogging>, PipelineError> {
        let logged = if let Some(state) = &self.logging {
            let wiring =
                Slot::wiring(self.state).map_err(|error| PipelineError::Wiring(Box::new(error)))?;
            Some(LoggedRequest {
                state: Arc::clone(state),
                parking: None,
                success: Arc::clone(&wiring.success),
            })
        } else {
            None
        };
        Ok(Arc::new(ChatRequestLogging {
            logged,
            tracker: self.state.shared.http.tracker.clone(),
            now: SystemTime::now,
        }))
    }

    pub(crate) async fn prepare<Source>(
        &self,
        tail: &Source,
        data: &JsonMap,
        source: SharedSource,
        hidden: JsonMap,
    ) -> Result<(HeaderMap, Frames), LlmApiFailure>
    where
        Source: TailSource,
    {
        let call = tail.tail();
        let cost = hidden.get("response_cost").cloned();
        let custom = success_headers(tail, data, &hidden, cost)?;
        let headers = hooked_headers(call, data, &JsonValue::Null, custom).await;
        let cleanup = disconnect_cleanup(
            self.state,
            self.request_logging()?,
            call.call_id.unwrap_or_default(),
        );
        let generator = stream_generator(self.state, Arc::new(cleanup), None).await;
        let carried = serde_json::from_value::<JsonObject>(JsonValue::Object(hidden))
            .map_err(PipelineError::from)?;
        let mut request_data: BTreeMap<String, JsonValue> = data.clone().into_iter().collect();
        if let Some(model) = self.client_model.filter(|model| !model.is_empty()) {
            request_data.insert(CLIENT_MODEL_KEY.to_owned(), JsonValue::from(model));
        }
        let frames = generator.generate(GeneratorInput {
            response: StreamSource {
                items: source.items,
                hidden: carried,
                snapshot: source.snapshot,
            },
            key: call.key.clone(),
            request_data,
            request: Some(call.request.clone()),
            responses_stream_errors: false,
        });
        Ok((headers, frames))
    }
}
