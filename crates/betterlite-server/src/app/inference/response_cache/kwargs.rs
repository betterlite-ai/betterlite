use betterlite_cache::cache_key::value::{KeyObject, KeyValue};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;

const METADATA: &str = "metadata";
const MODEL_GROUP: &str = "model_group";

// router.py's forwarded kwargs: the deployment's litellm_params, the argument the attempt passes ahead of caching, the router's caching flag, then the request's own fields
pub(crate) fn generic_kwargs(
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
    if let Some(name) = prompt_field
        && let Some(prompt) = data.get(name)
    {
        let value = serde_json::from_value::<KeyValue>(JsonValue::clone(prompt))?;
        kwargs.insert(name.to_owned(), value);
    }
    kwargs.insert("caching".to_owned(), KeyValue::Bool(cache_responses));
    for (name, field) in data {
        // Router._acompletion takes the model group apart, and the generic attempt writes the deployment model over it in place
        if name == "model" {
            continue;
        }
        let value = serde_json::from_value::<KeyValue>(JsonValue::clone(field))?;
        kwargs.insert(name.clone(), value);
    }
    Ok(kwargs)
}

// a deployment attempt's kwargs (every call type but Responses and Messages), which _update_kwargs_with_deployment gives the group under metadata
pub(crate) fn call_kwargs(
    deployment: &ChatDeployment,
    data: &JsonMap,
    prompt_field: Option<&str>,
    cache_responses: bool,
) -> Result<KeyObject, serde_json::Error> {
    let mut kwargs = generic_kwargs(deployment, data, prompt_field, cache_responses)?;
    // the cache key reads the group from the metadata instead of the deployment model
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

// the router's generic attempt already formed {**data, "caching", **kwargs, "model"}, so its kwargs key the call in their own order, and its model is the deployment's
pub(crate) fn formed_kwargs(args: &RequestMap) -> Result<(String, KeyObject), serde_json::Error> {
    let model = match args.get("model") {
        Some(Json::Text(name)) => name.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    };
    let kwargs = args
        .iter()
        .map(|(name, field)| {
            let value = serde_json::to_value(field).and_then(serde_json::from_value::<KeyValue>)?;
            Ok((name.clone(), value))
        })
        .collect::<Result<KeyObject, serde_json::Error>>()?;
    Ok((model, kwargs))
}
