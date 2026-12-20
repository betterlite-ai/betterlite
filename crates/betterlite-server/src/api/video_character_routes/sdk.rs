use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_character_calls::error::CharacterCallFailure;
use betterlite_core::api::video_character_calls::handler::CharacterHandler;
use betterlite_core::api::video_character_calls::{
    CharacterCallDeps, CreateCharacterCall, DEFAULT_TIMEOUT_SECONDS, GetCharacterCall,
    avideo_create_character, avideo_get_character,
};
use betterlite_core::api::video_character_transport::service::CharacterTransport;
use betterlite_core::api::video_records::CharacterObject;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_core::operation::video_create_character::Direct;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Extra;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::videos::config::VideoCredentials;
use serde::Deserialize;

use super::catalog::Catalog;
use super::transport::Provider;
use crate::state::ServerState;

pub(super) struct Calls {
    pub(super) server: Arc<ServerState>,
    pub(super) catalog: Option<Arc<Catalog>>,
    pub(super) team_id: Option<String>,
    // The route plan chooses one of two shared ports, only that port can take the request log.
    pub(super) logging: Mutex<Option<LoggingState>>,
}

#[derive(Deserialize)]
struct Arguments {
    name: Option<String>,
    character_id: Option<String>,
    custom_llm_provider: String,
    litellm_call_id: Option<String>,
    timeout: Option<f64>,
    #[serde(flatten)]
    extra: Extra,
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

fn invalid(message: &str) -> VideoRouterError {
    let details = ResponseDetails::for_provider(message.to_owned(), None, "openai");
    VideoRouterError::Mapped {
        class: ErrorClass::BadRequest(Box::new(details)),
        message: message.to_owned(),
    }
}

impl Calls {
    async fn routed(&self, kind: VideoCallKind, model: &str, mut args: VideoCallArgs) -> Answer {
        let deployment = self
            .catalog
            .as_ref()
            .and_then(|view| {
                view.choose(
                    &self.server.executor,
                    model,
                    self.team_id.as_deref(),
                    args.specific_deployment,
                )
            })
            .ok_or_else(|| VideoRouterError::not_found(kind, model))?;
        let provider = deployment
            .litellm_model
            .split_once('/')
            .map_or("openai", |(prefix, _)| prefix);
        args.fields
            .insert("custom_llm_provider".to_owned(), JsonValue::from(provider));
        args.fields.insert(
            "model".to_owned(),
            JsonValue::from(deployment.litellm_model.clone()),
        );
        self.invoke(args, Some(deployment)).await
    }

    async fn invoke(&self, mut args: VideoCallArgs, deployment: Option<&ChatDeployment>) -> Answer {
        let values = JsonValue::Object(args.fields);
        let mut fields: Arguments = serde_path_to_error::deserialize(values)
            .map_err(|error| invalid(&format!("invalid {}", error.path())))?;
        if fields.custom_llm_provider != "openai" {
            return Err(invalid("unsupported character provider"));
        }
        let upload = args.uploads.pop();
        let (filename, bytes) = upload.map(|file| (file.filename, file.bytes)).unzip();
        let provider = self.provider(deployment, filename.as_deref());
        fields.extra.shift_remove("ssl_verify");
        let mut log = self
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| invalid("character call already started"))?;
        if fields.timeout.is_none() {
            fields.timeout = deployment.map(|selected| selected.timeout_seconds);
        }
        let character = self.send(fields, bytes, &provider, &mut log).await?;
        response(&character, deployment)
    }

    async fn send(
        &self,
        fields: Arguments,
        bytes: Option<Vec<u8>>,
        provider: &Provider<'_>,
        log: &mut LoggingState,
    ) -> Result<CharacterObject, VideoRouterError> {
        let shared = &self.server.shared;
        let tls = TlsPolicy::resolve(&self.server.config, &shared.environment, None)
            .map_err(|_error| invalid("invalid TLS settings"))?;
        let mut clients = HttpClients::new(tls, Arc::clone(&shared.client.policy));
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
        let mut transport =
            CharacterTransport::with_generated_boundary(provider, &mut clients, log, &env);
        let timeout = self.server.config.litellm_settings.request_timeout;
        let deps = CharacterCallDeps {
            redactor: env.redactor,
            request_timeout_seconds: timeout.unwrap_or(DEFAULT_TIMEOUT_SECONDS),
        };
        fields
            .run(&mut transport, deps, bytes)
            .await
            .map_err(|error| VideoRouterError::Mapped {
                message: env.redactor.redact_string(&error.to_string()),
                class: error.class,
            })
    }

    fn provider<'call>(
        &self,
        deployment: Option<&'call ChatDeployment>,
        filename: Option<&'call str>,
    ) -> Provider<'call> {
        let settings = &self.server.config.sections.resource_sdk_settings;
        let credentials = VideoCredentials {
            api_key: deployment.and_then(|selected| selected.api_key.clone()),
            params_api_key: None,
            global_api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            environment_api_key: settings.openai_api_key.clone(),
        };
        Provider {
            credentials,
            filename,
            base: deployment
                .map(|selected| selected.api_base.as_str())
                .filter(|base| !base.is_empty()),
        }
    }
}

impl Arguments {
    async fn run(
        self,
        handler: &mut dyn CharacterHandler,
        deps: CharacterCallDeps<'_>,
        bytes: Option<Vec<u8>>,
    ) -> Result<CharacterObject, CharacterCallFailure> {
        if let Some(content) = bytes {
            let call = CreateCharacterCall {
                name: self.name.unwrap_or_default(),
                video: SuppliedMedia::Bytes(content),
                custom_llm_provider: self.custom_llm_provider,
                litellm_call_id: self.litellm_call_id,
                timeout: self.timeout,
                extra: self.extra,
                extra_body: None,
                extra_query: None,
                extra_headers: None,
                mock_response: None,
                is_async: true,
            };
            avideo_create_character(handler, deps, &call).await
        } else {
            let call = GetCharacterCall {
                character_id: self.character_id.unwrap_or_default(),
                custom_llm_provider: self.custom_llm_provider,
                litellm_call_id: self.litellm_call_id,
                timeout: self.timeout,
                extra: self.extra,
                extra_body: None,
                extra_query: None,
                extra_headers: None,
                mock_response: None,
                is_async: true,
            };
            avideo_get_character(handler, deps, &call).await
        }
    }
}

fn response(character: &CharacterObject, deployment: Option<&ChatDeployment>) -> Answer {
    let mut body =
        serde_json::to_value(character).map_err(|_error| invalid("invalid character"))?;
    let mut hidden: Object =
        transcode(&character.hidden_params).map_err(|_error| invalid("invalid metadata"))?;
    if let Some(selected) = deployment {
        hidden
            .entry("model_id")
            .or_insert_with(|| JsonValue::from(selected.model_id.clone()));
        hidden
            .entry("custom_llm_provider")
            .or_insert_with(|| JsonValue::from("openai"));
        hidden.insert(
            "api_base".to_owned(),
            JsonValue::from(selected.api_base.clone()),
        );
    }
    if let Some(fields) = body.as_object_mut() {
        fields.insert("_hidden_params".to_owned(), JsonValue::Object(hidden));
    }
    Ok(VideoReply::Json(body))
}
