pub mod config_source;
pub mod elevenlabs;
pub mod live_reads;
pub mod mappers;
mod minimax_config;
pub mod operations;
mod runway_config;
pub mod settings;
pub mod soniox;

use std::error::Error as StdError;
use std::future::{Ready, ready};
use std::io::{Error as IoError, ErrorKind};
use std::iter::successors;

use betterlite_error::dispatch::{DispatchInput, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_redact::secret::Redactor;
use h2::Error as StreamError;
use hyper::Error as HyperError;
use tokio::sync::Mutex;
use url::Url;

use crate::api::speech_call::call::SpeechCall;
use crate::api::speech_call::error::{SpeechCallError, SpeechFailure};
use crate::api::speech_call::operations::{SpeechConfigSource, SpeechOperations};
use crate::api::speech_call::service::SpeechDispatch;
use crate::api::speech_call_plan::error::AspeechError;
use crate::api::speech_call_plan::{AspeechKeywords, SpeechInvoker, SpeechReturn};
use crate::api::speech_chat_bridge::SpeechCompletions;
use crate::api::transcription_call::error::raw_exception;

// A MiniMax connection failure carries a synthetic 500 even when the first lookup identified OpenAI.
const MINIMAX_CONNECTION: &str = "MinimaxError";

impl AspeechError<SpeechCallError> {
    #[must_use]
    pub fn provider_class(&self, redactor: &Redactor) -> Option<ErrorClass> {
        let Self::Raised {
            model,
            provider,
            error,
        } = self
        else {
            return None;
        };
        if let SpeechCallError::Resolution(source) = error {
            // The resolver already raised BadRequest, even when the model name looks like a provider error.
            let details =
                ResponseDetails::for_provider(source.to_string(), Some(model.clone()), provider);
            return Some(ErrorClass::BadRequest(Box::new(details)));
        }
        if let SpeechCallError::Sdk {
            class: MINIMAX_CONNECTION,
            message,
        } = error
        {
            let mut raw = raw_exception(message, Some(500), model, provider);
            raw.status_code_is_synthesized = true;
            return Some(dispatch(&DispatchInput::Raw(Box::new(raw)), redactor));
        }
        match self.exception(redactor)?.failure {
            SpeechFailure::Mapped(class) => Some(class),
            SpeechFailure::Class { .. } => None,
        }
    }
}

impl AspeechKeywords for SpeechCall {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn api_base(&self) -> Option<&str> {
        self.api_base.as_deref()
    }

    fn custom_llm_provider(&self) -> Option<&str> {
        self.custom_llm_provider.as_deref()
    }

    fn force_async(&mut self) {
        self.aspeech = true;
    }
}

impl<T, C, S, O> SpeechInvoker<SpeechCall> for SpeechDispatch<'_, T, C, S, O>
where
    T: SpeechTransport,
    C: SpeechCompletions<Error = SpeechCallError> + Sync,
    S: SpeechConfigSource + Sync,
    O: SpeechOperations + Sync,
{
    type Context = Mutex<LoggingState>;
    type Answer = BinaryContent;
    type Error = SpeechCallError;
    type Pending = Ready<Result<BinaryContent, SpeechCallError>>;

    async fn speech(
        &self,
        call: &SpeechCall,
        logging: &Self::Context,
    ) -> Result<SpeechReturn<Self::Answer, Self::Pending>, Self::Error> {
        let request = ResolutionRequest {
            model: &call.model,
            custom_llm_provider: call.custom_llm_provider.as_deref(),
            api_base: call.api_base.as_deref().or(call.base_url.as_deref()),
            api_key: call.api_key.as_ref(),
        };
        let resolved = resolve(&request, self.resolution)?;
        let mut state = logging.lock().await;
        Ok(SpeechReturn::Coroutine(ready(
            self.dispatch(call, &resolved, &mut *state).await,
        )))
    }
}

fn retry_submission(
    client: &ProxiedClient,
    url: &Url,
    error: &TransportError,
    httpx: bool,
) -> bool {
    if let TransportError::Connect(source) = error {
        // Hyper-util wraps CONNECT reads in a private tunnel error, so stop before its nested socket reset.
        let mut causes = successors(source.source(), |cause| cause.source())
            .take_while(|cause| cause.to_string() != "tunnel error: io error establishing tunnel");
        return source.is_dns()
            || client.policy.route(source.url().unwrap_or(url)).is_none()
            || httpx
                && causes.any(|cause| {
                    cause.to_string() == "tunnel error: unexpected end of file"
                        || cause.downcast_ref::<IoError>().is_some_and(|socket| {
                            matches!(
                                socket.kind(),
                                ErrorKind::ConnectionRefused
                                    | ErrorKind::ConnectionReset
                                    | ErrorKind::UnexpectedEof
                                    // rustls reports handshake alerts as InvalidData during connect.
                                    | ErrorKind::InvalidData
                            )
                        })
                });
    }
    let before_headers = matches!(error, TransportError::Request(_));
    if !(before_headers || httpx && matches!(error, TransportError::Body(_))) {
        return false;
    }
    successors(error.source(), |source| source.source()).any(|source| retry_cause(source, httpx))
}

fn retry_error(failure: TransportError) -> TransportError {
    if let TransportError::Deadline(source) | TransportError::ConnectTimeout(source) = failure {
        TransportError::Request(source)
    } else {
        failure
    }
}

fn retry_cause(source: &(dyn StdError + 'static), httpx: bool) -> bool {
    if !httpx {
        return source
            .downcast_ref::<IoError>()
            .is_some_and(|socket| socket.kind() == ErrorKind::ConnectionReset);
    }
    if let Some(protocol) = source.downcast_ref::<HyperError>() {
        return protocol.is_incomplete_message()
            || protocol.is_parse()
            || protocol
                .source()
                .and_then(|cause| cause.downcast_ref::<IoError>())
                .is_some_and(framing_error);
    }
    source
        .downcast_ref::<StreamError>()
        .is_some_and(StreamError::is_remote)
}

fn framing_error(error: &IoError) -> bool {
    if error.kind() == ErrorKind::UnexpectedEof {
        return true;
    }
    if !matches!(
        error.kind(),
        ErrorKind::InvalidInput | ErrorKind::InvalidData
    ) {
        return false;
    }
    // Hyper's chunk decoder and TLS share IO error kinds. Only replay known HTTP framing errors.
    let message = error.to_string().to_ascii_lowercase();
    message.starts_with("invalid chunk ")
        || message.starts_with("invalid trailer ")
        || message.starts_with("invalid header ")
        || matches!(message.as_str(), "partial header" | "invalid new line")
}

mod tests;
