use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::OnceCell;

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
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use uuid::Uuid;

use super::edit::Uploads;
use super::{ImageCalls, error};

pub(crate) const GENERATE: &str = "aimage_generation";
pub(crate) const EDIT: &str = "aimage_edit";
pub(crate) const RAW_PROMPT: &str = "_betterlite_image_prompt";

pub(crate) struct ImageProvider {
    pub(crate) calls: Arc<ImageCalls>,
    pub(crate) dispatch: Arc<Dispatch>,
}

pub(super) struct Attempt<C> {
    pub(super) calls: C,
    pub(super) headers: Arc<OnceCell<ResponseHeaders>>,
}

impl ImageProvider {
    pub(crate) async fn send(
        &self,
        deployment: &ChatDeployment,
        args: &RequestMap,
        files: Option<&Uploads>,
        headers: Arc<OnceCell<ResponseHeaders>>,
    ) -> Result<Json, ImageRouteFailure> {
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        });
        let calls = Arc::new(Attempt {
            calls: Arc::clone(&self.calls),
            headers,
        });
        let operation = operation(calls, deployment, args, files);
        match self.dispatch.execute(operation, &context).await {
            Ok(CallResult::ImageGeneration(result)) => Ok(result.body),
            Ok(CallResult::ImageEdit(result)) => Ok(result.body),
            Ok(_other) => Err(error::provider_failure(
                500,
                "unexpected image result".to_owned(),
            )),
            Err(source) => Err(error::dispatch_failure(&source)),
        }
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
