use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_state::LoggingState;
use std::sync::{Arc, Mutex, PoisonError};

use crate::call_wrapper::error::plain_error;
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_character_calls::error::{CharacterCallError, failure};
use betterlite_core::api::video_character_calls::{
    CharacterCallDeps, CreateCharacterCall, DEFAULT_PROVIDER, GetCharacterCall,
    avideo_create_character, avideo_get_character,
};
use betterlite_core::api::video_character_transport::service::CharacterTransport;
use betterlite_core::api::video_edit_call::{VideoEditDeps, avideo_edit};
use betterlite_core::api::video_edit_transport::config::VideoLogging;
use betterlite_core::api::video_edit_transport::handler::VideoTransport;
use betterlite_core::api::video_edit_transport::seams::{
    SharedErrorConvert, VideoLoggingHandle, VideoPreCall,
};
use betterlite_core::api::video_extension_call::{VideoExtensionDeps, avideo_extension};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_core::api::video_selection::{VideoConfigTag, get_provider_video_config};
use betterlite_core::operation::video_edit::{Calls, Input, Job};
use betterlite_error::error::class_message;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use std::mem;

use super::{Answer, Session, invalid, json};

macro_rules! character {
    ($session:ident, $ty:ident, $call:ident, $unsupported:ident, $($key:ident: $value:expr),+ $(,)?) => {{
        let request = $ty {
            $($key: $value,)+
            custom_llm_provider: $session.fields.take("custom_llm_provider")?.unwrap_or_else(|| DEFAULT_PROVIDER.to_owned()),
            extra_headers: $session.fields.take("extra_headers")?,
            extra_body: $session.fields.take("extra_body")?,
            extra_query: $session.fields.take("extra_query")?,
            mock_response: $session.fields.take("mock_response")?,
            litellm_call_id: $session.fields.take("litellm_call_id")?,
            timeout: $session.fields.take("timeout")?,
            is_async: true,
            extra: $session.fields.kwargs()?,
        };
        let provider = &request.custom_llm_provider;
        if request.mock_response.is_none()
            && let Ok(id) = provider.parse::<ProviderId>()
            && let Ok(Some(tag)) = get_provider_video_config(None, id)
            && !matches!(tag, VideoConfigTag::OpenAi) {
            let error = CharacterCallError::$unsupported { provider: provider.clone() };
            return Err(failure(error, provider, &$session.sdk.redactor).class);
        }
        let mut clients = HttpClients::new($session.sdk.tls.clone(), Arc::clone(&$session.sdk.client.policy));
        let state = $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner);
        let mut handler = CharacterTransport::with_generated_boundary(
            &$session.provider, &mut clients, state, &$session.env,
        );
        let deps = CharacterCallDeps {
            redactor: &$session.sdk.redactor,
            request_timeout_seconds: $session.sdk.timeout_seconds,
        };
        let object = $call(&mut handler, deps, &request).await.map_err(|error| error.class)?;
        json(&object)
    }};
}

impl Session<'_> {
    pub(super) async fn create_character(mut self) -> Answer {
        let media = self
            .fields
            .media("video", &self.provider)?
            .ok_or_else(|| invalid("video"))?;
        character!(self, CreateCharacterCall, avideo_create_character, CreateUnsupported,
            name: self.fields.required("name")?, video: media,
        )
    }

    pub(super) async fn get_character(mut self) -> Answer {
        character!(self, GetCharacterCall, avideo_get_character, GetUnsupported,
            character_id: self.fields.required("character_id")?,
        )
    }

    pub(super) async fn change(mut self, job: Job) -> Answer {
        let mut fields = mem::take(&mut self.fields.0);
        fields.insert("litellm_logging_obj".to_owned(), JsonValue::Bool(true));
        let args = VideoCallArgs {
            fields,
            uploads: self.provider.upload.iter().cloned().collect(),
            specific_deployment: false,
        };
        job.direct(&self, args).await.map_err(|error| match error {
            VideoRouterError::Mapped { class, .. }
            | VideoRouterError::MappedWithHeaders { class, .. } => class,
            VideoRouterError::NotFound(source) => plain_error(&source.to_string()),
        })
    }
}

macro_rules! invoke {
    ($session:ident, $transport:ident, $deps:ident, $call:ident, $input:ident) => {{
        let deps = $deps {
            configs: &$session.provider,
            handler: &$transport,
            logging: &$session.logging,
            redactor: &$session.sdk.redactor,
            request_timeout: $session.timeout,
            client: None,
        };
        $call(&deps, &$input).await.map_err(|error| error.class)
    }};
}

#[async_trait]
impl Calls for Session<'_> {
    async fn invoke(&self, input: Input<'_>) -> Result<VideoReply, VideoRouterError> {
        let log = EditLog {
            state: &self.logging,
            env: &self.env,
        };
        let transport = VideoTransport::new(self.sdk, &log, &SharedErrorConvert);
        let answer = match input {
            Input::Edit(edit) => invoke!(self, transport, VideoEditDeps, avideo_edit, edit),
            Input::Extension(extension) => invoke!(
                self,
                transport,
                VideoExtensionDeps,
                avideo_extension,
                extension
            ),
        };
        answer
            .and_then(|object| json(&object))
            .map_err(|class| VideoRouterError::Mapped {
                message: class_message(&class),
                class,
            })
    }
}

struct EditLog<'call, 'sdk> {
    state: &'call Mutex<LoggingState>,
    env: &'call PrePostEnv<'sdk>,
}

impl VideoLoggingHandle for EditLog<'_, '_> {
    fn pre_call(&self, call: &VideoPreCall<'_>) -> Result<(), PrePostError> {
        let headers = call
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), Json::Text(value.clone())))
            .collect();
        let request = PreCall {
            input: Json::Text(call.input.to_owned()),
            model: None,
            additional_args: AdditionalArgs {
                api_base: Some(call.api_base.to_owned()),
                headers: Some(headers),
                complete_input_dict: Some(RawBody::Object(call.complete_input_dict.clone())),
                passthrough: [("video_id".to_owned(), Json::Text(call.video_id.to_owned()))]
                    .into_iter()
                    .collect(),
                request_str: None,
                openai_sdk: None,
            },
        };
        let mut logging = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        pre_call(&mut logging, &request, self.env).map(|_output| ())
    }

    fn logging_object(&self) -> VideoLogging {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        VideoLogging {
            model_call_details: state.model_call_details.clone(),
        }
    }
}
