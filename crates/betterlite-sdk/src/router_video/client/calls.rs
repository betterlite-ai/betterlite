use super::provider::retrieve::decode_page;
use super::{Answer, JsonValue as Value, PoisonError, Session, VideoReply, json, plain_error};
use betterlite_core::api::video_content_call::error::VideoContentCallError as Content;
use betterlite_core::api::video_content_call::handler::ContentTransportHandler;
use betterlite_core::api::video_content_call::{VideoContentCaller, VideoContentRequest};
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_list_call::{ListRequest, VideoListCall, avideo_list};
use betterlite_core::api::video_remix_call::error::{VideoCallError, VideoCallFailure, failure};
use betterlite_core::api::video_remix_call::shared::VideoCallDeps;
use betterlite_core::api::video_remix_call::{RemixRequest, VideoRemixCall, avideo_remix};
use betterlite_core::api::video_remix_list_transport::VideoRemixListTransport;
use betterlite_core::api::video_remix_list_transport::error::VideoRemixListTransportError as WireError;
use betterlite_core::api::video_status_call::error::VideoStatusCallError as Status;
use betterlite_core::api::video_status_call::{VideoStatusCaller as Lookup, VideoStatusRequest};
use betterlite_core::api::video_status_transport as status;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::videos::VideoOptions;
use betterlite_redact::secret::Redactor;

// Status and content use separate SDK types with the same lookup arguments except for variant.
macro_rules! retrieve {
    ($session:ident, $request:ident, $caller:ident, $handler:expr, $call:ident $(, $key:ident: $value:expr)? $(,)?) => {{
        let request = read_args!($session.fields, $request, kwargs;
            custom_llm_provider, extra_headers, extra_body, extra_query;
            video_id: $session.fields.take("video_id")?,
            $($key: $value,)?
            timeout: $session.fields.duration()?,
        );
        let caller = $caller {
            redactor: $session.provider.sdk.redactor.as_ref().clone(),
            providers: $session.provider,
            handler: $handler,
            request_timeout: $session.timeout,
        };
        let state = $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner);
        caller.$call(request, None, state).await
    }};
}

macro_rules! page_call {
    ($session:ident, $ty:ident, $wrapper:ident, $call:ident $(, $context:expr)?; $($key:ident),+ $(,)?) => {{
        let call = read_args!($session.fields, $ty, extra;
            custom_llm_provider, api_key, api_base, api_version, extra_headers, extra_query,
            extra_body, mock_response, litellm_metadata, litellm_call_id, user, $($key),+;
            timeout: Some($session.fields.timeout_seconds()?),
        );
        let deps = VideoCallDeps {
            configs: &$session.provider,
            logging: $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner),
            env: &$session.env,
            redactor: &$session.provider.sdk.redactor,
            request_timeout_seconds: $session.provider.sdk.timeout_seconds,
        };
        let transport = VideoRemixListTransport { source: $session.provider.clients };
        let request = $wrapper { transport: &transport, deps, call: &call, client: None };
        $call(request $(, $context)?).await
    }};
}

impl Session<'_> {
    pub(super) async fn generation(mut self) -> Answer {
        let sdk = self.provider.sdk;
        let snapshot = sdk.catalog.model_cost.load();
        let context = &sdk.catalog.context(&snapshot);
        let request = self.fields.generation(&self.provider)?;
        let caller = VideoGenerationCaller {
            providers: self.provider,
            handler: TransportGenerationHandler,
            redactor: sdk.redactor.as_ref().clone(),
            request_timeout: self.timeout,
            drop_params: sdk.drop_params,
        };
        let state = self.logging.get_mut();
        let log = LogContext {
            state: state.unwrap_or_else(PoisonError::into_inner),
            env: &self.env,
        };
        let response = caller.avideo_generation(request, None, context, log).await;
        json(&response.map_err(|failed| failed.class)?)
    }

    pub(super) async fn retrieve(mut self, download: bool) -> Answer {
        if download {
            return match retrieve!(self, VideoContentRequest, VideoContentCaller,
                ContentTransportHandler, avideo_content,
                variant: self.fields.take("variant")?,
            ) {
                Ok(bytes) => Ok(VideoReply::Bytes(bytes)),
                Err(Content::Mapped { class, .. } | Content::MappedWithHeaders { class, .. }) => {
                    Err(class)
                }
                Err(error) => Err(plain_error(&error.to_string())),
            };
        }
        let handler = status::handler::VideoStatusHandler {
            factories: self.provider.clients,
            logging: &self.env,
            converter: &status::error::StatusConverter,
        };
        match retrieve!(self, VideoStatusRequest, Lookup, handler, avideo_status) {
            Ok(object) => json(&object),
            Err(Status::Mapped { class, .. }) => Err(class),
            Err(error) => Err(plain_error(&error.to_string())),
        }
    }

    pub(super) async fn list_or_remix(mut self, remix: bool) -> Answer {
        if remix {
            let result =
                page_call!(self, VideoRemixCall, RemixRequest, avideo_remix; video_id, prompt);
            return json(&result.map_err(|failed| failed.class)?);
        }
        let sdk = self.provider.sdk;
        let snapshot = sdk.catalog.model_cost.load();
        let context = &sdk.catalog.context(&snapshot);
        let fields = &self.fields.0;
        let info = fields.get("model_info").filter(|_| sdk.python_router);
        let id = info.and_then(|model| model.get("id")).cloned();
        let group = |key: &str| fields.get(key)?.get("model_group").cloned();
        let route = group("litellm_metadata").or_else(|| group("metadata"));
        let result =
            page_call!(self, VideoListCall, ListRequest, avideo_list, context; after, limit, order);
        let mut reply = match result {
            Ok(page) => json(&page)?,
            Err(failed) if sdk.python_router => recover_page(failed, &sdk.redactor)?,
            Err(failed) => return Err(failed.class),
        };
        let empty = || Value::Object(VideoOptions::new());
        if let (Some(model), VideoReply::Json(Value::Object(output))) = (id, &mut reply)
            && let Value::Object(hidden) = fill(output, "_hidden_params", empty())
        {
            fill(hidden, "model_id", model);
            if let Value::Object(headers) = fill(hidden, "additional_headers", empty()) {
                let key = "x-litellm-model-group".to_owned();
                headers.insert(key, route.unwrap_or_default());
            }
        }
        Ok(reply)
    }
}

// Python decodes the provider's page even when its HTTP status indicates failure.
fn recover_page(mut failed: VideoCallFailure, redactor: &Redactor) -> Answer {
    if let VideoCallError::Transport(WireError::Provider(error)) = &mut failed.error
        && !error.status_code_is_synthesized
    {
        let source = match decode_page(error.message.as_bytes()) {
            Ok(page) => return json(&page),
            Err(source) => source,
        };
        error.status_code = 500;
        error.status_code_is_synthesized = true;
        error.message = source.to_string();
        return Err(failure(failed.error, "openai", redactor).class);
    }
    Err(failed.class)
}

fn fill<'map>(fields: &'map mut VideoOptions, key: &str, default: Value) -> &'map mut Value {
    let value = fields.entry(key).or_insert(Value::Null);
    if value.is_null() {
        *value = default;
    }
    value
}
