use std::io;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::future::ready;
use futures_util::stream::{BoxStream, once};

use crate::api::responses_routes::stream::StreamCall;
use crate::app::inference::chat_stream::logged_request;
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator, GeneratorInput};
use crate::sse_data_generator::types::StreamSource;
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;

// select_data_generator for /v1/responses: the production generator, its cleanup and stream hooks holding the request's logging object and parking
pub(crate) struct ResponsesGenerator {
    pub(crate) server: Arc<ServerState>,
}

impl ResponsesGenerator {
    // B8605's cleanup for each stream as the chat route builds it, over the request's logging object and its armed parking
    fn cleanup(&self, call: &StreamCall) -> Result<DisconnectCleanup<UserAPIKeyAuth>, io::Error> {
        let parking = call.parking.as_ref();
        let logged =
            logged_request(&self.server, Some(&call.logging), parking).map_err(io::Error::other)?;
        let state = call.logging.lock().unwrap_or_else(PoisonError::into_inner);
        let call_id = state.litellm_call_id.clone();
        drop(state);
        let logging = ChatRequestLogging {
            logged,
            tracker: self.server.shared.http.tracker.clone(),
            now: SystemTime::now,
        };
        Ok(disconnect_cleanup(
            &self.server,
            Arc::new(logging),
            &call_id,
        ))
    }
}

impl AsyncDataGenerator<StreamCall> for ResponsesGenerator {
    type Response = StreamSource;
    type Stream = BoxStream<'static, Result<Bytes, io::Error>>;

    fn generate(&self, input: GeneratorInput<StreamSource, StreamCall>) -> Self::Stream {
        let cleanup = match self.cleanup(&input.key) {
            Ok(cleanup) => cleanup,
            Err(error) => return once(ready(Err(error))).boxed(),
        };
        let StreamCall { key, parking, .. } = input.key;
        let routed = GeneratorInput {
            response: input.response,
            key,
            request_data: input.request_data,
            request: input.request,
            responses_stream_errors: input.responses_stream_errors,
        };
        let server = Arc::clone(&self.server);
        // stream_generator reads the callbacks and the router when the stream starts, as LiteLLM's generator does
        once(async move {
            let generator = stream_generator(&server, Arc::new(cleanup), parking).await;
            generator.generate(routed)
        })
        .flatten()
        .boxed()
    }
}
