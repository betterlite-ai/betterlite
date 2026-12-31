use super::operations::answer::answered;
use super::transport::RecordingClient;
use crate::api::rerank_routes::direct::environment;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;
use betterlite_provider::vertex_media_dispatch::image_media::{VertexImages, identity_settings};
use betterlite_vertex::credential_sources::sdk::SystemClock;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::image_edit::ImageEditRequest;
use betterlite_core::operation::image_generation::{ImageGenerationRequest, ImageRouteFailure};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use uuid::Uuid;

use super::edit::Uploads;
use super::{ImageCalls, error};

pub(crate) const GENERATE: &str = "aimage_generation";
pub(crate) const EDIT: &str = "aimage_edit";
pub(crate) const RAW_PROMPT: &str = "_betterlite_image_prompt";

pub(crate) struct ImageProvider {
    pub(crate) calls: Arc<ImageCalls>,
    pub(crate) dispatch: Arc<Dispatch>,
    pub(crate) server: Weak<ServerState>,
    pub(crate) now: fn() -> SystemTime,
    pub(crate) id: fn() -> Uuid,
}

pub(super) struct Attempt<C> {
    pub(super) calls: C,
    pub(super) client: RecordingClient,
}

impl ImageProvider {
    pub(crate) async fn send(
        &self,
        deployment: &ChatDeployment,
        args: &RequestMap,
        files: Option<&Uploads>,
        client: RecordingClient,
    ) -> Result<Json, ImageRouteFailure> {
        let context = CallContext::start(CallInputs {
            now: self.now,
            id: self.id,
            deadline: None,
            privacy: false,
        });
        let dispatch = self.dispatcher(&deployment.litellm_model, &client)?;
        let calls = Arc::new(Attempt {
            calls: Arc::clone(&self.calls),
            client,
        });
        let operation = operation(calls, deployment, args, files);
        let reply = match dispatch.execute(operation, &context).await {
            Ok(CallResult::ImageGeneration(result)) => Ok(result.reply),
            Ok(CallResult::ImageEdit(result)) => Ok(result.reply),
            Ok(_other) => Err(error::provider_failure(
                500,
                "unexpected image result".to_owned(),
            )),
            Err(source) => Err(error::dispatch_failure(&source)),
        }?;
        Ok(answered(reply)?.body)
    }

    // Vertex bypasses the route's SDK adapters, so its media port needs the same attempt transport.
    fn dispatcher(
        &self,
        model: &str,
        client: &RecordingClient,
    ) -> Result<Arc<Dispatch>, ImageRouteFailure> {
        if !model.starts_with("vertex_ai/") && !model.starts_with("vertex_ai_beta/") {
            return Ok(Arc::clone(&self.dispatch));
        }
        let state = self
            .server
            .upgrade()
            .ok_or_else(|| error::provider_failure(500, "missing image server".to_owned()))?;
        let sections = &state.config.sections;
        let images = VertexImages {
            identity: sections
                .vertex_image_identity_settings(&environment(&state))
                .map(|settings| identity_settings(&settings)),
            shaping: sections.vertex_schema_shaping.clone(),
            cache: vertex_credential_cache(&state),
            transport: client.clone(),
            clock: Arc::new(SystemClock),
        };
        let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
        Ok(Arc::new(dispatch.with_image_media(Arc::new(images))))
    }
}

fn operation(
    calls: Arc<Attempt<Arc<ImageCalls>>>,
    deployment: &ChatDeployment,
    args: &RequestMap,
    files: Option<&Uploads>,
) -> Operation {
    let model_id = deployment.model_id.clone();
    let call_id = text_of(args, "litellm_call_id").unwrap_or_default();
    // Dispatch looks the id up again. Give it only the resolved row, including any per-request overrides.
    let dispatch = Arc::new(Dispatch::new(
        vec![deployment.clone()],
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    ));
    let mut options = provider_options(args);
    let prompt = options.shift_remove("prompt");
    if let Some(uploads) = files {
        return Operation::ImageEdit(ImageEditRequest {
            call_id,
            model_id,
            dispatch,
            calls,
            options,
            prompt: text_of(args, "prompt"),
            image: (!uploads.image.is_empty()).then(|| uploads.image.clone()),
            mask: (!uploads.mask.is_empty()).then(|| uploads.mask.clone()),
        });
    }
    let text = match options.shift_remove(RAW_PROMPT).or(prompt) {
        Some(Json::Text(text)) => text,
        Some(
            other
            @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)),
        ) => {
            options.insert("prompt".to_owned(), other);
            String::new()
        }
        None => String::new(),
    };
    Operation::ImageGeneration(ImageGenerationRequest {
        call_id,
        model_id,
        dispatch,
        calls,
        prompt: text,
        optional_params: options,
    })
}

fn provider_options(args: &RequestMap) -> RequestMap {
    let mut options = args.clone();
    for field in [
        "model",
        "messages",
        "litellm_call_id",
        "_betterlite_startup_index",
        "file",
        "client",
        "api_key",
        "api_base",
        "timeout",
    ] {
        options.shift_remove(field);
    }
    options
}
