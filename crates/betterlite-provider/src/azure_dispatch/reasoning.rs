use crate::operation::OperationError;
use crate::prepared::body;
use betterlite_azure::chat_params::capabilities::model_map_lookup_name;
use betterlite_azure::chat_params::{error::ChatParamsError, gpt5, o_series};
use betterlite_context::chat_config_selection::azure::is_o_series_model;
use betterlite_models::params::{ParameterError, ParameterPolicy};
use betterlite_openai::completion_chat_bridge::overrides;
use betterlite_openai::completion_chat_bridge::reasoning::Reasoning;
use betterlite_openai::reasoning_models::DropParams;
use betterlite_prompts::arguments::json::Object;
use futures_executor::block_on;

pub(super) fn supported(config: &Reasoning<'_>, model: &str) -> Vec<&'static str> {
    let mut flags = &config.flags;
    let catalog = &config.catalog;
    if is_o_series_model(config.model) {
        block_on(o_series::supported_params(&mut flags, model, catalog))
    } else {
        block_on(gpt5::supported_params(&mut flags, model, catalog))
    }
}

pub(super) fn unsupported(model: &str, error: &ChatParamsError) -> OperationError {
    OperationError::Parameters {
        source: ParameterError::Unsupported {
            model: model.to_owned(),
            names: vec![error.to_string()],
        },
    }
}

pub(super) fn map_reasoning(
    config: &Reasoning<'_>,
    input: Object,
    policy: &ParameterPolicy,
    names: &[&str],
) -> Result<Object, OperationError> {
    let mut params = body::convert(input)?;
    let drops = DropParams {
        global: false,
        request: policy.drop_params,
    };
    let model = config.model;
    let result = if is_o_series_model(model) {
        block_on(config.map_o_series(&mut params, drops, names)).map_err(ChatParamsError::from)
    } else {
        let mut flags = &config.flags;
        let lookup = model_map_lookup_name(model);
        config.map_gpt(&lookup, &mut params, drops, |mapping| {
            block_on(gpt5::map_params(&mut flags, mapping))
        })
    };
    let mut mapped = body::convert(result.map_err(|error| unsupported(model, &error))?)?;
    overrides::restore(&mut mapped, body::convert(params)?, policy);
    Ok(mapped)
}
