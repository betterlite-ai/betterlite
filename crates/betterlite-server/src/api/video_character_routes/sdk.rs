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
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_core::operation::video_create_character::Direct;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_logging::{logging_pre_post::env::TracingSink, logging_state::LoggingState};
use betterlite_models::{decisions::Extra, identity::provider_id::ProviderId};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::genai::session::logging_env;
use serde::Deserialize;

use super::{catalog::Catalog, transport::Provider};
use crate::state::ServerState;

pub(super) struct Calls {
    pub(super) server: Arc<ServerState>,
    pub(super) catalog: Option<Arc<Catalog>>,
    pub(super) team_id: Option<String>,
    // The route plan chooses one of two shared ports, only that port can take the request log.
    pub(super) logging: Mutex<Option<LoggingState>>,
}

#[derive(Deserialize)]
pub(super) struct Arguments {
    name: Option<String>,
    character_id: Option<String>,
    pub(super) custom_llm_provider: String,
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

// Until RouterVideo is installed this adapter can only be used by the two character entries.
macro_rules! character_router {
    ($($method:ident => $kind:ident),* $(,)?) => {
        #[async_trait]
        impl VideoRouterCalls for Calls {
            async fn avideo_create_character(&self, model: &str, args: VideoCallArgs) -> Answer {
                self.routed(VideoCallKind::CreateCharacter, model, args).await
            }

            async fn avideo_get_character(&self, model: &str, args: VideoCallArgs) -> Answer {
                self.routed(VideoCallKind::GetCharacter, model, args).await
            }

            $(async fn $method(&self, model: &str, _args: VideoCallArgs) -> Answer {
                Err(VideoRouterError::not_found(VideoCallKind::$kind, model))
            })*
        }
    };
}

character_router!(
    avideo_generation => Generation,
    avideo_list => List,
    avideo_status => Status,
    avideo_remix => Remix,
    avideo_content => Content,
    avideo_edit => Edit,
    avideo_extension => Extension,
);

pub(super) fn invalid(message: &str) -> VideoRouterError {
    let details = ResponseDetails::for_provider(message.to_owned(), None, "");
    VideoRouterError::Mapped {
        class: ErrorClass::BadRequest(Box::new(details)),
        message: message.to_owned(),
    }
}

impl Calls {
    async fn routed(&self, kind: VideoCallKind, model: &str, mut args: VideoCallArgs) -> Answer {
        let executor = &self.server.executor;
        let team = self.team_id.as_deref();
        let missing = || VideoRouterError::not_found(kind, model);
        let view = self.catalog.as_ref().ok_or_else(missing)?;
        let selected = view
            .choose(executor, model, team, args.specific_deployment)
            .ok_or_else(missing)?;
        let name = &selected.litellm_model;
        let settings = &self.server.config.sections.provider_resolution;
        let rows = &executor.deployments;
        let id = &selected.model_id;
        let index = rows.iter().position(|row| &row.model_id == id);
        let declared = index.and_then(|slot| settings.deployments.get(slot)?.as_deref());
        let prefix = name.split_once('/').map(|(slug, _)| slug);
        let provider = declared
            .filter(|slug| !slug.is_empty())
            .or_else(|| prefix.filter(|slug| slug.parse::<ProviderId>().is_ok()))
            .map(str::to_owned)
            .or_else(|| (view.router.inferred)(name))
            .unwrap_or_else(|| DEFAULT_PROVIDER.to_owned());
        let fields = &mut args.fields;
        fields.insert("custom_llm_provider".to_owned(), JsonValue::from(provider));
        fields.insert("model".to_owned(), JsonValue::from(name.clone()));
        self.invoke(args, Some(selected)).await
    }

    async fn invoke(&self, mut args: VideoCallArgs, deployment: Option<&ChatDeployment>) -> Answer {
        let values = JsonValue::Object(args.fields);
        let mut fields: Arguments = serde_path_to_error::deserialize(values)
            .map_err(|error| invalid(&format!("invalid {}", error.path())))?;
        let upload = args.uploads.pop();
        let (filename, bytes) = upload.map(|file| (file.filename, file.bytes)).unzip();
        let provider =
            Provider::resolve(&self.server, &fields, deployment, filename.as_deref()).await?;
        let log = {
            let mut slot = self.logging.lock().unwrap_or_else(PoisonError::into_inner);
            slot.take()
        };
        let mut state = log.ok_or_else(|| invalid("character call already started"))?;
        let configured = deployment.map(|row| row.timeout_seconds);
        fields.timeout = fields.timeout.or(configured);
        let shared = &self.server.shared;
        let tls = TlsPolicy::resolve(&self.server.config, &shared.environment, None)
            .map_err(|_error| invalid("invalid TLS settings"))?;
        let mut clients = HttpClients::new(tls, Arc::clone(&shared.client.policy));
        let mut env = logging_env(&self.server.executor.redactor, &TracingSink);
        env.now = self.server.virtual_key_auth.clock.now().fixed_offset();
        let mut transport =
            CharacterTransport::with_generated_boundary(&provider, &mut clients, &mut state, &env);
        let timeout = self.server.config.litellm_settings.request_timeout;
        let deps = CharacterCallDeps {
            redactor: env.redactor,
            request_timeout_seconds: timeout.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        };
        let character = fields
            .run(&mut transport, deps, bytes)
            .await
            .map_err(|error| VideoRouterError::Mapped {
                message: env.redactor.redact_string(&error.to_string()),
                class: error.class,
            })?;
        response(&character, deployment)
    }
}

impl Arguments {
    async fn run(
        self,
        handler: &mut dyn CharacterHandler,
        deps: CharacterCallDeps<'_>,
        bytes: Option<Vec<u8>>,
    ) -> Result<CharacterObject, CharacterCallFailure> {
        macro_rules! call {
            ($kind:ident, $($field:ident),+) => {
                $kind {
                    $($field,)+
                    timeout: self.timeout,
                    custom_llm_provider: self.custom_llm_provider,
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

fn response(character: &CharacterObject, deployment: Option<&ChatDeployment>) -> Answer {
    let mut body: Object = transcode(character).map_err(|_error| invalid("invalid character"))?;
    let mut hidden: Object =
        transcode(&character.hidden_params).map_err(|_error| invalid("invalid metadata"))?;
    if let Some(selected) = deployment {
        let model = JsonValue::from(selected.model_id.clone());
        hidden.entry("model_id").or_insert(model);
        let base = JsonValue::from(selected.api_base.clone());
        hidden.insert("api_base".to_owned(), base);
    }
    body.insert("_hidden_params".to_owned(), JsonValue::Object(hidden));
    Ok(VideoReply::Json(JsonValue::Object(body)))
}
