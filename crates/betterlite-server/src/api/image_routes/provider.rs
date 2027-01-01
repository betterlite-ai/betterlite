use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, Weak};
use std::time::SystemTime;

use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::image_generation_call::call::GenericParams;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::image_edit::ImageEditRequest;
use betterlite_core::operation::image_generation::{ImageGenerationRequest, ImageRouteFailure};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::text_completion_execution::request::check_size;
use betterlite_provider::vertex_media_dispatch::image_media::{VertexImages, identity_settings};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use uuid::Uuid;

use super::error::{dispatch_failure, provider_failure};
use super::{ImageCalls, edit::Uploads, transport::RecordingClient};
use crate::api::rerank_routes::direct::environment;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

mod pricing;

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
        mut client: RecordingClient,
    ) -> Result<Json, ImageRouteFailure> {
        let context = CallContext::start(CallInputs {
            now: self.now,
            id: self.id,
            deadline: None,
            privacy: false,
        });
        let model = &deployment.litellm_model;
        let provider = model.split_once('/').map_or("", |(name, _)| name);
        let mut options = args.clone();
        let server = self.server.upgrade();
        Self::apply_defaults(server.as_deref(), deployment, &mut options, files.is_some());
        prepare_headers(&mut options, provider, files.is_some(), &mut client)?;
        let dispatch = self.dispatcher(provider, &client)?;
        let calls = Arc::new(Attempt {
            calls: Arc::clone(&self.calls),
            client,
        });
        let operation = operation(calls, deployment, options, files);
        match dispatch.execute(operation, &context).await {
            Ok(CallResult::ImageGeneration(result)) => Ok(result.body),
            Ok(CallResult::ImageEdit(result)) => Ok(result.body),
            Ok(_other) => Err(provider_failure(500, "unexpected image result".to_owned())),
            Err(source) => Err(dispatch_failure(&source)),
        }
    }

    // Vertex bypasses the route's SDK adapters, so its media port needs the same attempt transport.
    fn dispatcher(
        &self,
        provider: &str,
        client: &RecordingClient,
    ) -> Result<Arc<Dispatch>, ImageRouteFailure> {
        if !matches!(provider, "vertex_ai" | "vertex_ai_beta") {
            return Ok(Arc::clone(&self.dispatch));
        }
        let state = self
            .server
            .upgrade()
            .ok_or_else(|| provider_failure(500, "missing image server".to_owned()))?;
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

fn merged_headers(input: &RequestMap) -> Result<BTreeMap<String, String>, ImageRouteFailure> {
    let params =
        GenericParams::read(input).map_err(|source| provider_failure(400, source.to_string()))?;
    let fields = params.merged_headers();
    let lengths = fields
        .iter()
        .map(|(key, value)| key.len().saturating_add(value.len()));
    check_size("extra_headers", lengths)
        .map_err(|limit| provider_failure(limit.status, limit.message))?;
    Ok(fields)
}

fn prepare_headers(
    options: &mut RequestMap,
    provider: &str,
    edit: bool,
    client: &mut RecordingClient,
) -> Result<(), ImageRouteFailure> {
    let google = matches!(provider, "vertex_ai" | "vertex_ai_beta" | "gemini");
    if google {
        let mut record = client.record.lock().unwrap_or_else(PoisonError::into_inner);
        provider.clone_into(&mut record.provider);
    }
    let mut input: RequestMap = ["headers", "extra_headers"]
        .into_iter()
        .filter_map(|name| options.shift_remove_entry(name))
        .collect();
    if google && !edit {
        // The generation handler validates only the extra headers in its optional parameters.
        input.shift_remove("headers");
        if let Some(Json::List(dropped)) = options.get("additional_drop_params")
            && dropped.contains(&Json::Text("extra_headers".to_owned()))
        {
            return Ok(());
        }
    }
    let mut fields = merged_headers(&input)?;
    if !google {
        options.extend(input);
        return Ok(());
    }
    if !edit && provider == "gemini" {
        // Gemini replaces these values before HTTP validation. Keep the authenticated request's fields.
        fields.retain(|name, _| {
            !name.eq_ignore_ascii_case("x-goog-api-key")
                && !name.eq_ignore_ascii_case("content-type")
        });
    }
    client.extra =
        header_map(&fields).map_err(|source| provider_failure(400, source.to_string()))?;
    Ok(())
}

fn arguments(options: &mut RequestMap, edit: bool) -> (String, Option<String>) {
    let call_id = text_of(options, "litellm_call_id").unwrap_or_default();
    options.shift_remove("litellm_call_id");
    let routing = ["model", "messages", "_betterlite_startup_index", "file"];
    let transport = ["client", "api_key", "api_base", "timeout"];
    for field in routing.into_iter().chain(transport) {
        options.shift_remove(field);
    }
    let prompt = text_of(options, "prompt");
    if prompt.is_some() || edit {
        options.shift_remove("prompt");
    }
    (call_id, prompt)
}

fn operation(
    calls: Arc<Attempt<Arc<ImageCalls>>>,
    deployment: &ChatDeployment,
    mut options: RequestMap,
    files: Option<&Uploads>,
) -> Operation {
    let model_id = deployment.model_id.clone();
    let (call_id, prompt) = arguments(&mut options, files.is_some());
    // Dispatch looks the id up again. Give it only the resolved row, including any per-request overrides.
    let dispatch = Arc::new(Dispatch::new(
        vec![deployment.clone()],
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    ));
    if let Some(uploads) = files {
        return Operation::ImageEdit(ImageEditRequest {
            call_id,
            model_id,
            prompt,
            image: (!uploads.image.is_empty()).then(|| uploads.image.clone()),
            mask: (!uploads.mask.is_empty()).then(|| uploads.mask.clone()),
            options,
            dispatch,
            calls,
        });
    }
    if let Some(raw) = options.shift_remove(RAW_PROMPT) {
        options.insert("prompt".to_owned(), raw);
    }
    Operation::ImageGeneration(ImageGenerationRequest {
        call_id,
        model_id,
        prompt: prompt.unwrap_or_default(),
        optional_params: options,
        dispatch,
        calls,
    })
}
