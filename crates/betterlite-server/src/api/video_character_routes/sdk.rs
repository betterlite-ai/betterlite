use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::{sections::settings::JsonValue, tls::TlsPolicy};
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_character_calls::error::CharacterCallFailure;
use betterlite_core::api::video_character_calls::handler::CharacterHandler;
use betterlite_core::api::video_character_calls::{
    CharacterCallDeps, CreateCharacterCall, DEFAULT_PROVIDER, DEFAULT_TIMEOUT_SECONDS,
    GetCharacterCall, avideo_create_character, avideo_get_character,
};
use betterlite_core::api::video_character_transport::service::CharacterTransport;
use betterlite_core::api::video_records::CharacterObject;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_core::operation::video_create_character::Direct;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::url_policy::base::ConfiguredBase;
use betterlite_logging::{logging_pre_post::env::TracingSink, logging_state::LoggingState};
use betterlite_models::decisions::Extra;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::genai::session::logging_env;
use secrecy::SecretString;
use serde::Deserialize;
use url::Url;

use super::transport::Provider;
use crate::state::ServerState;

pub(crate) struct Calls {
    pub(super) server: Arc<ServerState>,
    pub(super) config_ids: Arc<BTreeMap<String, usize>>,
    pub(super) logging: Mutex<Option<LoggingState>>,
}

// A failed or cancelled attempt returns the request log without holding a lock during I/O.
struct LogLease<'call> {
    slot: &'call Mutex<Option<LoggingState>>,
    state: Option<LoggingState>,
}

impl Drop for LogLease<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Arguments {
    name: Option<String>,
    character_id: Option<String>,
    custom_llm_provider: Option<String>,
    model: Option<String>,
    pub(super) api_base: Option<String>,
    pub(super) api_key: Option<SecretString>,
    litellm_call_id: Option<String>,
    timeout: Option<f64>,
    #[serde(flatten)]
    pub(super) extra: Extra,
}

type Answer = Result<VideoReply, VideoRouterError>;

#[async_trait]
impl Direct for Calls {
    async fn call(&self, args: VideoCallArgs) -> Answer {
        self.invoke(args, None).await
    }
}

pub(super) fn invalid(message: &str) -> VideoRouterError {
    let details = ResponseDetails::for_provider(message.to_owned(), None, "");
    VideoRouterError::Mapped {
        class: ErrorClass::BadRequest(Box::new(details)),
        message: message.to_owned(),
    }
}

impl Calls {
    pub(crate) async fn invoke(&self, mut args: VideoCallArgs, deployment: Option<&str>) -> Answer {
        let values = JsonValue::Object(args.fields);
        let mut fields: Arguments = serde_path_to_error::deserialize(values)
            .map_err(|error| invalid(&format!("invalid {}", error.path())))?;
        let upload = args.uploads.pop();
        let (filename, bytes) = upload.map(|file| (file.filename, file.bytes)).unzip();
        let index = deployment.and_then(|id| self.config_index(id, &fields));
        let name = self.provider_name(&fields, index).to_owned();
        let provider = Provider::resolve(
            &self.server,
            &mut fields,
            (&name, deployment, index),
            filename.as_deref(),
        )
        .await?;
        let character = self.send(&provider, &name, fields, bytes).await?;
        response(&character, deployment, provider.base.as_deref())
    }

    fn config_index(&self, id: &str, fields: &Arguments) -> Option<usize> {
        let index = *self.config_ids.get(id)?;
        let params = &self.server.config.model_list.get(index)?.litellm_params;
        // A live row can reuse an id with a different destination, where startup auth must not follow it.
        if params.model != fields.model || params.api_base != fields.api_base {
            return None;
        }
        Some(index)
    }

    fn provider_name<'call>(
        &'call self,
        fields: &'call Arguments,
        index: Option<usize>,
    ) -> &'call str {
        let configured = &self.server.config.sections.provider_resolution.deployments;
        index
            .and_then(|slot| configured.get(slot)?.as_deref())
            .filter(|name| !name.is_empty())
            .or(fields.custom_llm_provider.as_deref())
            .unwrap_or(DEFAULT_PROVIDER)
    }

    async fn send(
        &self,
        provider: &Provider<'_>,
        name: &str,
        fields: Arguments,
        bytes: Option<Vec<u8>>,
    ) -> Result<CharacterObject, VideoRouterError> {
        let shared = &self.server.shared;
        let tls = TlsPolicy::resolve(&self.server.config, &shared.environment, None)
            .map_err(|_error| invalid("invalid TLS settings"))?;
        let mut clients = HttpClients::new(tls, Arc::clone(&shared.client.policy));
        let mut env = logging_env(&self.server.executor.redactor, &TracingSink);
        env.now = self.server.virtual_key_auth.clock.now().fixed_offset();
        let log = self
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut lease = LogLease {
            slot: &self.logging,
            state: log,
        };
        let state = lease
            .state
            .as_mut()
            .ok_or_else(|| invalid("character log is in use"))?;
        let mut transport =
            CharacterTransport::with_generated_boundary(provider, &mut clients, state, &env);
        let timeout = self.server.config.litellm_settings.request_timeout;
        let deps = CharacterCallDeps {
            redactor: env.redactor,
            request_timeout_seconds: timeout.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        };
        fields
            .run(&mut transport, deps, (name, bytes))
            .await
            .map_err(|error| VideoRouterError::Mapped {
                message: env.redactor.redact_string(&error.to_string()),
                class: error.class,
            })
    }
}

impl Arguments {
    async fn run(
        self,
        handler: &mut dyn CharacterHandler,
        deps: CharacterCallDeps<'_>,
        (provider, bytes): (&str, Option<Vec<u8>>),
    ) -> Result<CharacterObject, CharacterCallFailure> {
        macro_rules! call {
            ($kind:ident, $($field:ident),+) => {
                $kind {
                    $($field,)+
                    timeout: self.timeout,
                    custom_llm_provider: provider.to_owned(),
                    extra_headers: None,
                    extra_query: None,
                    extra_body: None,
                    mock_response: None,
                    litellm_call_id: self.litellm_call_id,
                    extra: self.extra,
                    is_async: true,
                }
            };
        }
        if let Some(content) = bytes {
            let name = self.name.unwrap_or_default();
            let video = SuppliedMedia::Bytes(content);
            let call = call!(CreateCharacterCall, name, video);
            avideo_create_character(handler, deps, &call).await
        } else {
            let character_id = self.character_id.unwrap_or_default();
            let call = call!(GetCharacterCall, character_id);
            avideo_get_character(handler, deps, &call).await
        }
    }
}

fn response(character: &CharacterObject, deployment: Option<&str>, base: Option<&str>) -> Answer {
    let mut body: Object = transcode(character).map_err(|_error| invalid("invalid character"))?;
    let mut hidden: Object =
        transcode(&character.hidden_params).map_err(|_error| invalid("invalid metadata"))?;
    if let Some(id) = deployment {
        hidden
            .entry("model_id")
            .or_insert_with(|| JsonValue::from(id));
    }
    if let Some(url) = base
        && let Ok(parsed) = Url::parse(url)
        && let Ok(clean) = ConfiguredBase::parse(parsed, "api_base")
    {
        let safe = clean.authorization.map_or(url, |_auth| clean.url.as_str());
        hidden.insert("api_base".to_owned(), JsonValue::from(safe));
    }
    body.insert("_hidden_params".to_owned(), JsonValue::Object(hidden));
    Ok(VideoReply::Json(JsonValue::Object(body)))
}
