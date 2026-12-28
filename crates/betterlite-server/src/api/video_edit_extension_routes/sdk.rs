use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::api::video_edit_call::{VideoEditConfigLookup, VideoEditDeps, avideo_edit};
use betterlite_core::api::video_edit_transport::config::{BaseVideoConfig, Params, VideoLogging};
use betterlite_core::api::video_edit_transport::error::VideoClientError;
use betterlite_core::api::video_edit_transport::handler::VideoTransport;
use betterlite_core::api::video_edit_transport::seams::{
    SharedErrorConvert, VideoClientSource, VideoLoggingHandle, VideoPreCall,
};
use betterlite_core::api::video_extension_call::{
    VideoExtensionConfigLookup, VideoExtensionDeps, avideo_extension,
};
use betterlite_core::api::video_router_calls::{calls::VideoRouterError, types::VideoReply};
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_core::operation::video_edit::{Calls, Input, invalid};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(super) struct Session {
    pub(super) server: Arc<ServerState>,
    pub(super) logging: Arc<Mutex<LoggingState>>,
    pub(super) deployment: Option<ChatDeployment>,
    pub(super) filename: Option<String>,
}

impl VideoEditConfigLookup for Session {
    fn video_config(&self, tag: &VideoConfigTag) -> Option<&dyn BaseVideoConfig> {
        matches!(tag, VideoConfigTag::OpenAi).then_some(self)
    }
}
impl VideoExtensionConfigLookup for Session {
    fn video_config(&self, tag: &VideoConfigTag) -> Option<&dyn BaseVideoConfig> {
        VideoEditConfigLookup::video_config(self, tag)
    }
}
impl VideoClientSource for Session {
    type Client = ProxiedClient;
    fn sync_client(&self, _ssl_verify: Option<bool>) -> Result<Self::Client, VideoClientError> {
        Ok(self.server.shared.client.clone())
    }
    fn async_client(
        &self,
        _provider: &str,
        ssl_verify: Option<bool>,
    ) -> Result<Self::Client, VideoClientError> {
        self.sync_client(ssl_verify)
    }
}
impl VideoLoggingHandle for Session {
    fn pre_call(&self, call: &VideoPreCall<'_>) -> Result<(), PrePostError> {
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.server.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: self.server.virtual_key_auth.clock.now().fixed_offset(),
        };
        let headers = call
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
            .collect();
        let request = PreCall {
            input: Json::Text(call.input.to_owned()),
            model: None,
            additional_args: AdditionalArgs {
                api_base: Some(call.api_base.to_owned()),
                headers: Some(headers),
                complete_input_dict: Some(RawBody::Object(call.complete_input_dict.clone())),
                passthrough: Params::from([(
                    "video_id".to_owned(),
                    Json::Text(call.video_id.to_owned()),
                )]),
                request_str: None,
                openai_sdk: None,
            },
        };
        let mut state = self.logging.lock().unwrap_or_else(PoisonError::into_inner);
        pre_call(&mut state, &request, &env).map(|_output| ())
    }
    fn logging_object(&self) -> VideoLogging {
        VideoLogging {
            model_call_details: self
                .logging
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .model_call_details
                .clone(),
        }
    }
}

#[async_trait]
impl Calls for Session {
    async fn invoke(&self, input: Input<'_>) -> Result<VideoReply, VideoRouterError> {
        let handler = VideoTransport::new(self, self, &SharedErrorConvert);
        let redactor = &self.server.executor.redactor;
        let settings = &self.server.config;
        let seconds = settings
            .litellm_settings
            .request_timeout
            .unwrap_or(settings.sections.routing_timeouts.global.seconds);
        let request_timeout = Duration::try_from_secs_f64(seconds)
            .map_err(|_error| invalid("invalid request timeout".to_owned()))?;
        macro_rules! invoke {
            ($deps:ident, $function:ident, $call:ident) => {{
                let deps = $deps {
                    configs: self,
                    handler: &handler,
                    redactor,
                    request_timeout,
                    logging: &self.logging,
                    client: None,
                };
                $function(&deps, &$call)
                    .await
                    .map_err(|error| VideoRouterError::Mapped {
                        message: redactor.redact_string(&error.to_string()),
                        class: error.class,
                    })?
            }};
        }
        let object = match input {
            Input::Edit(call) => invoke!(VideoEditDeps, avideo_edit, call),
            Input::Extension(call) => invoke!(VideoExtensionDeps, avideo_extension, call),
        };
        serde_json::to_value(object)
            .map(VideoReply::Json)
            .map_err(|error| invalid(error.to_string()))
    }
}
