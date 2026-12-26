use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;

use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;

use super::convert;

// openai_chat_completions adds get_stream_options over the URL it posts to, unless EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER sent the call to the base handler
pub(crate) fn sdk_stream_options(
    deployment: &Deployment,
    url: &str,
    optional: &mut Object,
) -> Result<(), OperationError> {
    let experimental = deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler);
    if experimental {
        return Ok(());
    }
    let mut options: IndexMap<String, JsonValue> = convert(&*optional)?;
    apply_stream_options(&mut options, url);
    *optional = convert(options)?;
    Ok(())
}
