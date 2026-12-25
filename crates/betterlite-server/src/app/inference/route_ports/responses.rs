use std::io;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::future::ready;
use futures_util::stream::{BoxStream, once};

use crate::api::responses_routes::stream::StreamCall;
use crate::app::inference::chat_stream::cleanup::disconnect_cleanup;
use crate::app::inference::chat_stream::logged_request;
use crate::app::inference::chat_stream::logging::ChatRequestLogging;
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator, GeneratorInput};
use crate::management_effects::wrapper::default_management_auth;
use crate::sse_data_generator::types::StreamSource;
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;

// select_data_generator for /v1/responses: the production generator, its cleanup holding the request's own logging object
pub(crate) struct ResponsesGenerator {
    pub(crate) server: Arc<ServerState>,
}

impl ResponsesGenerator {
    // the caller's key and B8605's cleanup, built for each stream as the chat route builds them
    fn per_stream(
        &self,
        call: &StreamCall,
    ) -> Result<(UserAPIKeyAuth, DisconnectCleanup<UserAPIKeyAuth>), io::Error> {
        let principal = call.context.as_ref().map(|caller| &caller.principal);
        let source_key = principal.and_then(|caller| caller.source_key.0.as_ref());
        let key = default_management_auth(source_key).map_err(io::Error::other)?;
        let logged =
            logged_request(&self.server, Some(&call.logging), None).map_err(io::Error::other)?;
        let state = call.logging.lock().unwrap_or_else(PoisonError::into_inner);
        let call_id = state.litellm_call_id.clone();
        drop(state);
        let logging = ChatRequestLogging {
            logged,
            tracker: self.server.shared.http.tracker.clone(),
            now: SystemTime::now,
        };
        let cleanup = disconnect_cleanup(&self.server, Arc::new(logging), call_id);
        Ok((key, cleanup))
    }
}

impl AsyncDataGenerator<StreamCall> for ResponsesGenerator {
    type Response = StreamSource;
    type Stream = BoxStream<'static, Result<Bytes, io::Error>>;

    fn generate(&self, input: GeneratorInput<StreamSource, StreamCall>) -> Self::Stream {
        let (key, cleanup) = match self.per_stream(&input.key) {
            Ok(parts) => parts,
            Err(error) => return once(ready(Err(error))).boxed(),
        };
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
            let generator = stream_generator(&server, Arc::new(cleanup), None).await;
            generator.generate(routed)
        })
        .flatten()
        .boxed()
    }
}
