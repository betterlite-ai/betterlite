use betterlite_core::api::video_character_calls::error::{CharacterCallError, failure};
use betterlite_core::api::video_character_calls::{
    CharacterCallDeps, CreateCharacterCall, DEFAULT_PROVIDER, GetCharacterCall,
    avideo_create_character, avideo_get_character,
};
use betterlite_core::api::video_character_transport::service::CharacterTransport;
use betterlite_core::api::video_edit_call as edit;
use betterlite_core::api::video_edit_transport::config::VideoLogging;
use betterlite_core::api::video_edit_transport::handler::VideoTransport;
use betterlite_core::api::video_edit_transport::seams::{
    SharedErrorConvert, VideoLoggingHandle, VideoPreCall,
};
use betterlite_core::api::video_extension_call as extension;
use betterlite_core::api::video_selection::{VideoConfigTag, get_provider_video_config};
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;

use super::{Answer, EditLog, Job, JsonValue, PoisonError, RequestMap, Session, invalid, json};

macro_rules! character {
    ($session:ident, $ty:ident, $call:ident, $unsupported:ident, $($key:ident: $value:expr),+ $(,)?) => {{
        let request = read_args!($session.fields, $ty, extra;
            extra_headers, extra_body, extra_query, mock_response, litellm_call_id;
            $($key: $value,)+
            custom_llm_provider: $session.fields.take::<Option<String>>("custom_llm_provider")?.unwrap_or_else(|| DEFAULT_PROVIDER.to_owned()),
            timeout: Some($session.fields.timeout_seconds()?),
            is_async: true,
        );
        let provider = &request.custom_llm_provider;
        if request.mock_response.is_none()
            && let Ok(id) = provider.parse::<ProviderId>()
            && let Ok(Some(tag)) = get_provider_video_config(None, id)
            && !matches!(tag, VideoConfigTag::OpenAi) {
            let error = CharacterCallError::$unsupported { provider: provider.clone() };
            return Err(failure(error, provider, &$session.provider.sdk.redactor).class);
        }
        let mut clients = $session.provider.clients;
        let state = $session.logging.get_mut().unwrap_or_else(PoisonError::into_inner);
        let mut handler = CharacterTransport::with_generated_boundary(
            &$session.provider, &mut clients, state, &$session.env,
        );
        let deps = CharacterCallDeps {
            redactor: &$session.provider.sdk.redactor,
            request_timeout_seconds: $session.provider.sdk.timeout_seconds,
        };
        let object = $call(&mut handler, deps, &request).await.map_err(|error| error.class)?;
        json(&object)
    }};
}

macro_rules! invoke {
    ($session:ident, $transport:ident, $fields:ident, $body:ident, $api:ident, $deps:ident, $ty:ident, $call:ident, $key:ident: $value:expr) => {{
        let deps = $api::$deps {
            configs: &$session.provider,
            handler: &$transport,
            logging: &$session.logging,
            redactor: &$session.provider.sdk.redactor,
            request_timeout: $session.timeout,
            client: None,
        };
        let provider = $fields.take::<Option<String>>("custom_llm_provider")?;
        let headers: Option<_> = $fields.take("extra_headers")?;
        let query: Option<_> = $fields.take("extra_query")?;
        let request = $api::$ty {
            video_id: &$fields.take::<String>("video_id")?,
            prompt: &$fields.take::<String>("prompt")?,
            $key: $value,
            timeout: $fields.duration()?,
            custom_llm_provider: provider.as_deref(),
            extra_headers: headers.as_ref(),
            extra_query: query.as_ref(),
            extra_body: $body.as_ref(),
            kwargs: &$fields.kwargs()?,
        };
        let object = $api::$call(&deps, &request)
            .await
            .map_err(|error| error.class)?;
        json(&object)
    }};
}

pub(super) async fn create_character(mut session: Session<'_>) -> Answer {
    let media = session.fields.media("video", &session.provider)?;
    character!(session, CreateCharacterCall, avideo_create_character, CreateUnsupported,
        name: session.fields.take("name")?, video: media.ok_or_else(|| invalid("video"))?,
    )
}

pub(super) async fn get_character(mut session: Session<'_>) -> Answer {
    character!(session, GetCharacterCall, avideo_get_character, GetUnsupported,
        character_id: session.fields.take("character_id")?,
    )
}

pub(super) async fn change(session: Session<'_>, job: Job) -> Answer {
    let log = EditLog {
        state: &session.logging,
        env: &session.env,
    };
    let transport = VideoTransport::new(session.provider.clients, &log, &SharedErrorConvert);
    let mut fields = session.fields;
    if let Some(JsonValue::String(raw)) = fields.0.get("extra_body") {
        let body = serde_json::from_str(raw).map_err(|_syntax| invalid("extra_body"))?;
        fields.0.insert("extra_body".to_owned(), body);
    }
    let extra_body: Option<_> = fields.take("extra_body")?;
    let logging = "litellm_logging_obj".to_owned();
    fields.0.insert(logging, JsonValue::Bool(true));
    match job {
        Job::Edit => {
            let video = fields.media("video", &session.provider)?;
            invoke!(session, transport, fields, extra_body, edit, VideoEditDeps, VideoEditCall, avideo_edit, video: video.as_ref())
        }
        Job::Extension => {
            let seconds = fields.take::<String>("seconds")?;
            invoke!(session, transport, fields, extra_body, extension, VideoExtensionDeps, VideoExtensionCall, avideo_extension, seconds: &seconds)
        }
    }
}

impl VideoLoggingHandle for EditLog<'_, '_> {
    fn pre_call(&self, call: &VideoPreCall<'_>) -> Result<(), PrePostError> {
        let headers = call
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), Json::Text(value.clone())))
            .collect();
        let id = Json::Text(call.video_id.to_owned());
        let request = PreCall {
            input: Json::Text(call.input.to_owned()),
            model: None,
            additional_args: AdditionalArgs {
                api_base: Some(call.api_base.to_owned()),
                headers: Some(headers),
                complete_input_dict: Some(RawBody::Object(call.complete_input_dict.clone())),
                request_str: None,
                openai_sdk: None,
                passthrough: RequestMap::from([("video_id".to_owned(), id)]),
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
