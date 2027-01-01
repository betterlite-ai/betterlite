use std::path::PathBuf;

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::dotprompt_compilation::global::GlobalPromptDirectory;
use betterlite_prompts::dotprompt_compilation::init::factory::{
    DotpromptInitializerError, prompt_initializer,
};
use betterlite_prompts::dotprompt_compilation::init::manager::{DotpromptManager, PromptDataInput};
use betterlite_prompts::dotprompt_templates::content::dotprompt_content_to_json;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::initializers::PromptBackend;

use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

// Registered files and inline data overlay the global directory in the same manager.
pub(super) fn registered_dotprompt(
    directory: Option<&str>,
    spec: &PromptSpec,
) -> Result<DotpromptManager, PromptRuntimeError> {
    let params = &spec.litellm_params;
    let global = GlobalPromptDirectory::default();
    // Let the initializer validate any explicit directory in the spec.
    if directory.is_none()
        || !matches!(
            params.extra.get("prompt_directory"),
            None | Some(Json::Null)
        )
    {
        return Ok(prompt_initializer(params, spec, &global)?);
    }
    let file = match params.extra.get("prompt_file") {
        Some(Json::Text(path)) => Some(PathBuf::from(path)),
        None | Some(Json::Null) => None,
        Some(_) => return Ok(prompt_initializer(params, spec, &global)?),
    };
    let data = match params.extra.get("prompt_data") {
        Some(Json::Text(text)) => Some(PromptDataInput::Text(text.clone())),
        Some(Json::Object(fields)) => Some(PromptDataInput::Object(transcode(fields)?)),
        None | Some(Json::Null) if file.is_none() => params
            .dotprompt_content
            .as_deref()
            .map(dotprompt_content_to_json)
            .transpose()
            .map_err(DotpromptInitializerError::from)?
            .map(PromptDataInput::Object),
        None | Some(Json::Null) => None,
        Some(_) => return Ok(prompt_initializer(params, spec, &global)?),
    };
    let id = PromptBackend::DotPrompt.initializer(params, spec).prompt_id;
    Ok(
        DotpromptManager::new(directory.map(str::to_owned), file, data, id, &global)
            .map_err(DotpromptInitializerError::from)?,
    )
}
