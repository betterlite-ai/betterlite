pub(super) mod globals;
mod hidden;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::prompt_cache_accounting::Settings;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::records::{
    CallSettings, DROP_PARAMS_KEY, MOCK_RESPONSE_KEY, MessagesForwardCall,
};
use betterlite_core::api::messages_native_call::seams::{NativeMessagesCall, NativeMessagesPort};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_provider::api::messages_native_prepare::anthropic_send::live_target::LiveAnthropicTarget;
use betterlite_redact::secret::Redactor;
use betterlite_router_ports::call_ports::{MessagesDispatchResult, MessagesDispatcher};
use betterlite_sdk::router_generic::ports::{MessagesCallAnswer, MessagesStreamSource};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use serde_json::Deserializer;
use tokio::sync::Mutex as AsyncMutex;

use self::globals::{SettingsError, SettingsSource, SettingsWire};
use self::hidden::{hidden_params_of, stamp_hidden};
use crate::messages::session::{MessagesCore, cache_settings};

const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";

pub(crate) struct RouterMessages {
    pub(super) core: MessagesCore,
    pub(super) settings: Arc<dyn SettingsSource>,
    pub(super) environment: Box<dyn Fn() -> BTreeMap<String, String> + Send + Sync>,
}

impl RouterMessages {
    async fn read_settings(
        &self,
        input: &MessagesDispatchInput,
    ) -> Result<(CallSettings, Settings), SettingsError> {
        let text = match self.settings.read().await {
            Ok(raw) => raw,
            Err(error) => {
                // A native mock returns before provider selection and can run without Python.
                let mock = input.forwarded.get(MOCK_RESPONSE_KEY);
                if matches!(error, SettingsError::NoInterpreter)
                    && matches!(mock, Some(Json::Text(reply)) if !reply.is_empty())
                {
                    return Ok((input.settings, self.core.prompt_caching));
                }
                return Err(error);
            }
        };
        let mut decoder = Deserializer::from_str(&text);
        let wire: SettingsWire = serde_path_to_error::deserialize(&mut decoder)?;
        decoder.end()?;
        let caching = cache_settings(Some(&wire.prompt_caching), &self.core.host.environment)?;
        Ok((wire.settings, caching))
    }
}

#[async_trait]
impl NativeMessagesPort<()> for RouterMessages {
    async fn execute(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        if call.api_key.is_some()
            && call
                .api_base
                .as_deref()
                .is_some_and(|base| !base.is_empty())
        {
            return self.core.execute(call).await;
        }
        // Keep a single environment snapshot for this call's key and base, even across awaits.
        let secrets = LiveSecrets {
            lookup: Arc::clone(&self.core.secrets.lookup),
            environment: Arc::new(AsyncMutex::new((self.environment)())),
        };
        let target = LiveAnthropicTarget {
            secrets: &secrets,
            use_bearer_for_custom_base: self.core.use_bearer_for_custom_base,
        };
        self.core
            .host
            .send_to(call, &target)
            .await
            .map_err(MessagesFailure::into_native)
    }
}

#[async_trait]
impl MessagesDispatcher for RouterMessages {
    async fn dispatch(
        &self,
        mut input: MessagesDispatchInput,
    ) -> Result<MessagesDispatchResult, MessagesFailure> {
        let (settings, caching) = self
            .read_settings(&input)
            .await
            .map_err(|error| MessagesFailure::plain(error.to_string()))?;
        input.settings = settings;
        if let Some(flag) = input.forwarded.get_mut(DROP_PARAMS_KEY)
            && let Some(enabled) = router_drop_params(flag)
        {
            *flag = Json::Bool(enabled);
        }
        let model = input.request.as_ref().map(|request| request.model.clone());
        let typed_base = input
            .request
            .as_ref()
            .and_then(|request| request.api_base.as_deref());
        let hidden = hidden_params_of(&input.forwarded, typed_base);
        let outcome = self
            .core
            .dispatch_native(&input, caching, self)
            .await
            .map_err(|error| {
                let context = FailureContext {
                    model: model.as_deref().unwrap_or_default(),
                    provider: Some(ANTHROPIC),
                    redactor: &self.core.host.redactor,
                };
                context.dispatch(&error)
            })?;
        let result = stamp_hidden(outcome, &hidden)?;
        Ok(MessagesDispatchResult {
            result,
            source: Arc::new(RouterSource { hidden, model }),
        })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn chat(
        &self,
        _call: MessagesForwardCall,
    ) -> Result<MessagesCallAnswer, MessagesFailure> {
        Err(MessagesFailure::plain(String::from(CHAT_UNBUILT)))
    }

    #[cfg_attr(test, mutants::skip)]
    fn redactor(&self) -> &Redactor {
        &self.core.host.redactor
    }
}

fn router_drop_params(value: &Json) -> Option<bool> {
    // The Router's string parameter also accepts Pydantic's single-letter flags.
    if let Json::Text(text) = value {
        match text.trim() {
            "t" | "T" | "y" | "Y" => return Some(true),
            "f" | "F" | "n" | "N" => return Some(false),
            _ => {}
        }
    }
    normalize_drop_params(Some(value))
}

struct RouterSource {
    hidden: HiddenParams,
    model: Option<String>,
}

impl MessagesStreamSource for RouterSource {
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    #[cfg_attr(test, mutants::skip)]
    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    #[cfg_attr(test, mutants::skip)]
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn model(&self) -> Option<String> {
        self.model.clone()
    }
}
