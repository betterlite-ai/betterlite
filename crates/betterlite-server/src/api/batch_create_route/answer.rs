use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_provider_read::hidden::HiddenParams;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

const HIDDEN: &str = "_hidden_params";

// set_hidden_params over one call's kwargs: get_api_base reads their api_base, and the model id is their model_info.id
pub(in crate::api) fn hidden_params(
    args: &JsonObject,
    provider: &str,
    model: Option<&str>,
) -> HiddenParams {
    let api_base = text_of(args, "api_base");
    let mut hidden = HiddenParams::new(provider, model, api_base.as_deref());
    if let Some(Json::Object(info)) = args.get("model_info") {
        hidden.model_id = text_of(info, "id");
    }
    hidden
}

// a router answer is the deployment call's batch with the _hidden_params LiteLLMBatch carries beside it
pub(in crate::api) fn split_answer(
    answer: &Json,
) -> Result<(BatchObject, JsonMap), ResponseRewriteError> {
    let mut fields: JsonObject = transcode(answer)?;
    let hidden = match fields.shift_remove(HIDDEN) {
        Some(params) => transcode(&params)?,
        None => JsonMap::new(),
    };
    Ok((transcode(&fields)?, hidden))
}
