use std::sync::PoisonError;

use betterlite_core::api::video_content_call::error::VideoContentCallError;
use betterlite_core::api::video_content_call::handler::ContentTransportHandler;
use betterlite_core::api::video_content_call::{VideoContentCaller, VideoContentRequest};
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_list_call::{ListRequest, VideoListCall, avideo_list};
use betterlite_core::api::video_remix_call::shared::VideoCallDeps;
use betterlite_core::api::video_remix_call::{RemixRequest, VideoRemixCall, avideo_remix};
use betterlite_core::api::video_remix_list_transport::VideoRemixListTransport;
use betterlite_core::api::video_router_calls::types::VideoReply;
use betterlite_core::api::video_status_call::error::VideoStatusCallError;
use betterlite_core::api::video_status_call::{VideoStatusCaller, VideoStatusRequest};
use betterlite_core::api::video_status_transport::error::StatusConverter;
use betterlite_core::api::video_status_transport::handler::VideoStatusHandler;
use betterlite_logging::logging_pre_post::context::LogContext;

use super::{Answer, Session, json};
use crate::call_wrapper::error::plain_error;

// These three request types have the same provider options and a different set of named arguments.
macro_rules! request {
    ($ty:ident, $fields:expr, $($key:ident: $value:expr),+ $(,)?) => {
        $ty {
            $($key: $value,)+
            custom_llm_provider: $fields.take("custom_llm_provider")?,
            extra_headers: $fields.take("extra_headers")?,
            extra_body: $fields.take("extra_body")?,
            extra_query: $fields.take("extra_query")?,
            kwargs: $fields.kwargs()?,
        }
    };
}

macro_rules! page_call {
    ($session:ident, $ty:ident, $wrapper:ident, $call:ident $(, $context:expr)?; $($key:ident: $value:expr),+ $(,)?) => {{
        let call = $ty {
            $($key: $value,)+
            custom_llm_provider: $session.fields.take("custom_llm_provider")?,
            api_key: $session.fields.take("api_key")?,
            api_base: $session.fields.take("api_base")?,
            api_version: $session.fields.take("api_version")?,
            extra_headers: $session.fields.take("extra_headers")?,
            extra_query: $session.fields.take("extra_query")?,
            extra_body: $session.fields.take("extra_body")?,
            mock_response: $session.fields.take("mock_response")?,
            litellm_metadata: $session.fields.take("litellm_metadata")?,
            litellm_call_id: $session.fields.take("litellm_call_id")?,
            user: $session.fields.take("user")?,
            timeout: $session.fields.take("timeout")?,
            extra: $session.fields.kwargs()?,
        };
        let deps = VideoCallDeps {
            configs: &$session.provider,
            logging: $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner),
            env: &$session.env,
            redactor: &$session.sdk.redactor,
            request_timeout_seconds: $session.sdk.timeout_seconds,
        };
        let transport = VideoRemixListTransport { source: $session.sdk };
        let request = $wrapper { transport: &transport, deps, call: &call, client: None };
        $call(request $(, $context)?).await.map_err(|failure| failure.class)?
    }};
}

impl Session<'_> {
    pub(super) async fn generation(mut self) -> Answer {
        let request = request!(VideoGenerationRequest, self.fields,
            prompt: self.fields.required("prompt")?,
            model: self.fields.take("model")?,
            seconds: self.fields.seconds()?,
            size: self.fields.take("size")?,
            user: self.fields.take("user")?,
            timeout: self.fields.take("timeout")?,
            input_reference: self.fields.media("input_reference", &self.provider)?,
        );
        let caller = VideoGenerationCaller {
            providers: self.provider,
            handler: TransportGenerationHandler,
            redactor: self.sdk.redactor.as_ref().clone(),
            request_timeout: self.timeout,
            drop_params: self.sdk.drop_params,
        };
        let log = LogContext {
            state: self
                .logging
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
            env: &self.env,
        };
        let snapshot = self.sdk.catalog.model_cost.load();
        let context = self.sdk.catalog.context(&snapshot);
        let object = caller
            .avideo_generation(request, None, &context, log)
            .await
            .map_err(|failure| failure.class)?;
        json(&object)
    }

    pub(super) async fn content(mut self) -> Answer {
        let request = request!(VideoContentRequest, self.fields,
            video_id: self.fields.required("video_id")?,
            variant: self.fields.take("variant")?,
            timeout: self.fields.duration()?,
        );
        let caller = VideoContentCaller {
            providers: self.provider,
            handler: ContentTransportHandler,
            redactor: self.sdk.redactor.as_ref().clone(),
            request_timeout: self.timeout,
        };
        let state = self
            .logging
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        caller
            .avideo_content(request, None, state)
            .await
            .map(VideoReply::Bytes)
            .map_err(|error| {
                if let VideoContentCallError::Mapped { class, .. }
                | VideoContentCallError::MappedWithHeaders { class, .. } = error
                {
                    return class;
                }
                plain_error(&error.to_string())
            })
    }

    pub(super) async fn status(mut self) -> Answer {
        let request = request!(VideoStatusRequest, self.fields,
            video_id: self.fields.required("video_id")?,
            timeout: self.fields.duration()?,
        );
        let caller = VideoStatusCaller {
            providers: self.provider,
            handler: VideoStatusHandler {
                factories: self.sdk,
                logging: &self.env,
                converter: &StatusConverter,
            },
            redactor: self.sdk.redactor.as_ref().clone(),
            request_timeout: self.timeout,
        };
        let state = self
            .logging
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let object = caller
            .avideo_status(request, None, state)
            .await
            .map_err(|error| {
                if let VideoStatusCallError::Mapped { class, .. } = error {
                    return class;
                }
                plain_error(&error.to_string())
            })?;
        json(&object)
    }

    pub(super) async fn list(mut self) -> Answer {
        let snapshot = self.sdk.catalog.model_cost.load();
        let context = self.sdk.catalog.context(&snapshot);
        let object = page_call!(self, VideoListCall, ListRequest, avideo_list, &context;
            after: self.fields.take("after")?,
            limit: self.fields.take("limit")?,
            order: self.fields.take("order")?,
        );
        json(&object)
    }

    pub(super) async fn remix(mut self) -> Answer {
        let object = page_call!(self, VideoRemixCall, RemixRequest, avideo_remix;
            video_id: self.fields.required("video_id")?,
            prompt: self.fields.required("prompt")?,
        );
        json(&object)
    }
}
