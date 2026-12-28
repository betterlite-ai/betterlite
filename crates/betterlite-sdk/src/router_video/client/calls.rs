use betterlite_core::api::video_content_call::error::VideoContentCallError as Content;
use betterlite_core::api::video_content_call::handler::ContentTransportHandler;
use betterlite_core::api::video_content_call::{VideoContentCaller, VideoContentRequest};
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_list_call::{ListRequest, VideoListCall, avideo_list};
use betterlite_core::api::video_remix_call::error::VideoCallError;
use betterlite_core::api::video_remix_call::shared::VideoCallDeps;
use betterlite_core::api::video_remix_call::{RemixRequest, VideoRemixCall, avideo_remix};
use betterlite_core::api::video_remix_list_transport::VideoRemixListTransport;
use betterlite_core::api::video_remix_list_transport::error::VideoRemixListTransportError as WireError;
use betterlite_core::api::video_status_call::error::VideoStatusCallError;
use betterlite_core::api::video_status_call::{VideoStatusCaller as Lookup, VideoStatusRequest};
use betterlite_core::api::video_status_transport::error::StatusConverter;
use betterlite_core::api::video_status_transport::handler::VideoStatusHandler;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::videos::{VideoOptions, list::list_response};

use super::{Answer, JsonValue, PoisonError, Session, VideoReply, json, plain_error};

// Status and content use separate SDK types with the same lookup arguments except for variant.
macro_rules! retrieve {
    ($session:ident, $request:ident, $caller:ident, $handler:expr, $call:ident $(, $key:ident: $value:expr)? $(,)?) => {{
        let request = read_args!($session.fields, $request, kwargs;
            custom_llm_provider, extra_headers, extra_body, extra_query;
            video_id: $session.fields.required("video_id")?,
            $($key: $value,)?
            timeout: $session.fields.duration()?,
        );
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
        let call = read_args!($session.fields, $ty, extra;
            custom_llm_provider, api_key, api_base, api_version, extra_headers, extra_query,
            extra_body, mock_response, litellm_metadata, litellm_call_id, user;
            $($key: $value,)+
            timeout: Some($session.fields.timeout_seconds()?),
        );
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
                Err(Content::Mapped { class, .. } | Content::MappedWithHeaders { class, .. }) => {
                    Err(class)
                }
                Err(error) => Err(plain_error(&error.to_string())),
            };
        }
        let handler = VideoStatusHandler {
            factories: self.provider.clients,
            logging: &self.env,
            converter: &StatusConverter,
        };
        let status = retrieve!(self, VideoStatusRequest, Lookup, handler, avideo_status);
        match status {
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
        let mut reply = result.map_or_else(
            |failure| {
                if self.sdk.python_router
                    && let VideoCallError::Transport(WireError::Provider(error)) = failure.error
                    && !error.status_code_is_synthesized
                    && let Ok(body) = serde_json::from_str::<VideoOptions>(&error.message)
                {
                    if body.contains_key("data") {
                        let page = list_response(error.message.as_bytes(), Some("openai"))
                            .map_err(|_invalid| failure.class)?;
                        return json(&page);
                    }
                    return Ok(VideoReply::Json(JsonValue::Object(body)));
                }
                Err(failure.class)
            },
            |page| json(&page),
        )?;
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
