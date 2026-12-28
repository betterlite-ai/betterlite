use std::sync::PoisonError;

use betterlite_core::api::video_content_call::error::VideoContentCallError as ContentError;
use betterlite_core::api::video_content_call::handler::ContentTransportHandler;
use betterlite_core::api::video_content_call::{VideoContentCaller, VideoContentRequest};
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_list_call::{
    ListRequest, VideoListCall, VideoListReply, avideo_list,
};
use betterlite_core::api::video_remix_call::error::VideoCallError;
use betterlite_core::api::video_remix_call::shared::VideoCallDeps;
use betterlite_core::api::video_remix_call::{RemixRequest, VideoRemixCall, avideo_remix};
use betterlite_core::api::video_remix_list_transport::VideoRemixListTransport;
use betterlite_core::api::video_remix_list_transport::error::VideoRemixListTransportError as WireError;
use betterlite_core::api::video_status_call::error::VideoStatusCallError;
use betterlite_core::api::video_status_call::{VideoStatusCaller, VideoStatusRequest};
use betterlite_core::api::video_status_transport::error::StatusConverter;
use betterlite_core::api::video_status_transport::handler::VideoStatusHandler;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::resolution::ResolutionContext;

use super::{
    Answer, ErrorClass, Fields, JsonValue, Provider, Session, VideoReply, json, plain_error,
};

// Status and content use separate SDK types with the same lookup arguments except for variant.
macro_rules! retrieve {
    ($session:ident, $request:ident, $caller:ident, $handler:expr, $call:ident $(, $key:ident: $value:expr)? $(,)?) => {{
        let request = $request {
            video_id: $session.fields.required("video_id")?,
            $($key: $value,)?
            timeout: $session.fields.duration()?,
            custom_llm_provider: $session.fields.take("custom_llm_provider")?,
            extra_headers: $session.fields.take("extra_headers")?,
            extra_body: $session.fields.take("extra_body")?,
            extra_query: $session.fields.take("extra_query")?,
            kwargs: $session.fields.kwargs()?,
        };
        let caller = $caller {
            providers: $session.provider,
            handler: $handler,
            redactor: $session.sdk.redactor.as_ref().clone(),
            request_timeout: $session.timeout,
        };
        let state = $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner);
        caller.$call(request, None, state).await
    }};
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
            timeout: Some($session.fields.timeout_seconds()?),
            extra: $session.fields.kwargs()?,
        };
        let deps = VideoCallDeps {
            configs: &$session.provider,
            logging: $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner),
            env: &$session.env,
            redactor: &$session.sdk.redactor,
            request_timeout_seconds: $session.sdk.timeout_seconds,
        };
        let transport = VideoRemixListTransport { source: $session.provider.clients };
        let request = $wrapper { transport: &transport, deps, call: &call, client: None };
        $call(request $(, $context)?).await
    }};
}

impl Fields {
    pub(in crate::router_video) fn generation_request(
        mut self,
        provider: &Provider<'_>,
    ) -> Result<VideoGenerationRequest, ErrorClass> {
        Ok(VideoGenerationRequest {
            prompt: self.required("prompt")?,
            model: self.take("model")?,
            seconds: self.seconds()?,
            size: self.take("size")?,
            user: self.take("user")?,
            timeout: Some(self.timeout_seconds()?),
            input_reference: self.media("input_reference", provider)?,
            custom_llm_provider: self.take("custom_llm_provider")?,
            extra_headers: self.take("extra_headers")?,
            extra_body: self.take("extra_body")?,
            extra_query: self.take("extra_query")?,
            kwargs: self.kwargs()?,
        })
    }
}

impl Session<'_> {
    pub(super) async fn generation(mut self, context: &ResolutionContext<'_>) -> Answer {
        let request = self.fields.generation_request(&self.provider)?;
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
        let object = caller
            .avideo_generation(request, None, context, log)
            .await
            .map_err(|failure| failure.class)?;
        json(&object)
    }

    pub(super) async fn retrieve(mut self, download: bool) -> Answer {
        if download {
            let content = retrieve!(self, VideoContentRequest, VideoContentCaller,
                ContentTransportHandler, avideo_content,
                variant: self.fields.take("variant")?,
            );
            return match content {
                Ok(bytes) => Ok(VideoReply::Bytes(bytes)),
                Err(
                    ContentError::Mapped { class, .. }
                    | ContentError::MappedWithHeaders { class, .. },
                ) => Err(class),
                Err(error) => Err(plain_error(&error.to_string())),
            };
        }
        let handler = VideoStatusHandler {
            factories: self.provider.clients,
            logging: &self.env,
            converter: &StatusConverter,
        };
        match retrieve!(
            self,
            VideoStatusRequest,
            VideoStatusCaller,
            handler,
            avideo_status
        ) {
            Ok(object) => json(&object),
            Err(VideoStatusCallError::Mapped { class, .. }) => Err(class),
            Err(error) => Err(plain_error(&error.to_string())),
        }
    }

    pub(super) async fn list(mut self, context: &ResolutionContext<'_>) -> Answer {
        let fields = &self.fields.0;
        let info = fields.get("model_info").filter(|_| self.sdk.python_router);
        let route = info.and_then(|model| model.get("id")).map(|id| {
            let group = ["litellm_metadata", "metadata"].iter()
                .find_map(|key| fields.get(*key)?.get("model_group")?.as_str());
            serde_json::json!({"model_id": id, "additional_headers": {"x-litellm-model-group": group}})
        });
        let result = page_call!(self, VideoListCall, ListRequest, avideo_list, context;
            after: self.fields.take("after")?,
            limit: self.fields.take("limit")?,
            order: self.fields.take("order")?,
        );
        // Python returns the original list envelope even when the SDK classified its HTTP status.
        let page = result.or_else(|failure| {
            if self.sdk.python_router
                && let VideoCallError::Transport(WireError::Provider(error)) = failure.error
                && !error.status_code_is_synthesized
                && let Ok(body) = serde_json::from_str(&error.message)
            {
                return Ok(VideoListReply::Page(body));
            }
            Err(failure.class)
        })?;
        let mut reply = json(&page)?;
        if let (Some(hidden), VideoReply::Json(JsonValue::Object(output))) = (route, &mut reply) {
            output.insert("_hidden_params".to_owned(), hidden);
        }
        Ok(reply)
    }

    pub(super) async fn remix(mut self) -> Answer {
        let result = page_call!(self, VideoRemixCall, RemixRequest, avideo_remix;
            video_id: self.fields.required("video_id")?,
            prompt: self.fields.required("prompt")?,
        );
        json(&result.map_err(|failure| failure.class)?)
    }
}
