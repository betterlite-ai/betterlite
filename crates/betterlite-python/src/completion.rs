mod calls;
mod convert;
mod deployments;
pub(crate) mod error;
mod facts;
mod native;
pub(crate) mod ports;
mod session;
pub(crate) mod setup;
mod stream;
mod targets;
use self::convert::{CallWire, OutcomeParts, SettingsWire, parse};
use self::error::NativeError;
use self::native::NativeSession;
use self::ports::RegisteredPrices;
use self::session::SessionCore;
use self::stream::NativeChatStream;
use async_trait::async_trait;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_request::ports::PricingRegistration;
use pyo3::prelude::*;
use std::sync::Arc;
// The classes litellm.main reaches for: one session, its streams and the exception every failure carries.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<RegisteredPrices>()?;
    module.add("REGISTERED_PRICES", RegisteredPrices::default())?;
    module.add_class::<NativeSession>()?;
    module.add_class::<NativeChatStream>()?;
    module.add("NativeError", module.py().get_type::<NativeError>())?;
    Ok(())
}
// The completion leg of a RAG query: one Python session's client and call settings, run as litellm.acompletion.
pub(crate) struct RagCompletion {
    core: SessionCore,
    settings_text: String,
}
impl RagCompletion {
    pub(crate) fn router(
        pricing: Arc<dyn PricingRegistration + Send>,
    ) -> Result<Self, error::SessionError> {
        let mut target = Self::build("{}", "{}")?;
        target.core.pricing = pricing;
        Ok(target)
    }
    pub(crate) async fn register_prices(&self, arguments: RequestMap) -> Result<(), CallError> {
        self.core
            .register_prices(CallWire {
                arguments,
                settings: SettingsWire::default(),
            })
            .await
    }
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(
        settings_text: &str,
        session_text: &str,
    ) -> Result<Self, error::SessionError> {
        let core = SessionCore::build(session_text)?;
        let _checked: SettingsWire = parse(settings_text)?;
        Ok(Self {
            core,
            settings_text: settings_text.to_owned(),
        })
    }
}
#[async_trait]
impl CallTarget for RagCompletion {
    #[cfg_attr(test, mutants::skip)]
    fn name(&self) -> &'static str {
        "acompletion"
    }
    #[cfg_attr(test, mutants::skip)]
    async fn call(
        &self,
        request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let settings: SettingsWire = parse(&self.settings_text)
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        let wire = CallWire {
            arguments: request,
            settings,
        };
        let parts = Box::pin(self.core.call(wire, true)).await?;
        match parts {
            OutcomeParts::Response(text) => {
                let body: Json = parse(&text)
                    .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
                Ok(CallOutcome::Response(body))
            }
            OutcomeParts::Stream(texts) => {
                let mut chunks = Vec::with_capacity(texts.len());
                for text in texts {
                    let chunk: Json = parse(&text)
                        .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
                    chunks.push(chunk);
                }
                Ok(CallOutcome::ChatStream(ChatStream {
                    model_response: Json::List(chunks),
                    json_mode: false,
                    converted_from_mock: false,
                    additional_headers: AdditionalHeaders::new(),
                }))
            }
        }
    }
    #[cfg_attr(test, mutants::skip)]
    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}
