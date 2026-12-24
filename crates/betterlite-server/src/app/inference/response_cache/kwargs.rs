use betterlite_cache::cache_key::value::{KeyObject, KeyValue};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;

const METADATA: &str = "metadata";
const MODEL_GROUP: &str = "model_group";

// router.py's input_kwargs: the deployment's litellm_params, the prompt, the router's caching flag, then the request's own fields
pub(crate) fn call_kwargs(
    deployment: &ChatDeployment,
    data: &JsonMap,
    prompt_field: Option<&str>,
    cache_responses: bool,
) -> Result<KeyObject, serde_json::Error> {
    let mut kwargs = KeyObject::new();
    let model = KeyValue::String(deployment.litellm_model.clone());
    kwargs.insert("model".to_owned(), model);
    let api_base = KeyValue::String(deployment.api_base.clone());
    kwargs.insert("api_base".to_owned(), api_base);
    if let Some(prompt_name) = prompt_field
        && let Some(prompt) = data.get(prompt_name)
    {
        let value = serde_json::from_value::<KeyValue>(JsonValue::clone(prompt))?;
        kwargs.insert(prompt_name.to_owned(), value);
    }
    kwargs.insert("caching".to_owned(), KeyValue::Bool(cache_responses));
    for (name, field) in data {
        // Router._acompletion takes the model group apart from the kwargs it forwards
        if name == "model" {
            continue;
        }
        let value = serde_json::from_value::<KeyValue>(JsonValue::clone(field))?;
        kwargs.insert(name.clone(), value);
    }
    // _update_kwargs_with_deployment: the cache key reads the group from the metadata instead of the deployment model
    let group = KeyValue::String(deployment.model_group.clone());
    match kwargs.get_mut(METADATA) {
        Some(KeyValue::Object(metadata)) => {
            metadata.insert(MODEL_GROUP.to_owned(), group);
        }
        Some(
            KeyValue::Null
            | KeyValue::Bool(_)
            | KeyValue::Number(_)
            | KeyValue::String(_)
            | KeyValue::Array(_),
        )
        | None => {
            let created = KeyObject::from([(MODEL_GROUP.to_owned(), group)]);
            kwargs.insert(METADATA.to_owned(), KeyValue::Object(created));
        }
    }
    Ok(kwargs)
}
