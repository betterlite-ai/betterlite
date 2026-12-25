use betterlite_context::non_default_params::Params;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object as PromptObject;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use indexmap::IndexMap;

// get_optional_params deletes the call's additional_drop_params before a host config reads the optional params
pub(super) fn drop_host_params(
    mut params: PromptObject,
    kwargs: &IndexMap<String, Json>,
) -> Result<PromptObject, Box<NativeMessagesFailure>> {
    let drops = additional_drops(kwargs)?;
    for name in drops
        .iter()
        .filter(|name| !name.contains('.') && !name.contains('['))
    {
        params.shift_remove(name);
    }
    let nested: Vec<String> = drops
        .iter()
        .filter(|name| name.contains('.') || name.contains('['))
        .cloned()
        .collect();
    if nested.is_empty() {
        return Ok(params);
    }
    drop_nested(&params, &nested)
}

fn drop_nested(
    params: &PromptObject,
    nested: &[String],
) -> Result<PromptObject, Box<NativeMessagesFailure>> {
    let plain: Params = serde_json::to_value(params)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })?;
    let dropped = apply_nested_drop_params(plain, nested).map_err(|error| {
        Box::new(NativeMessagesFailure {
            class: String::from("BadRequestError"),
            message: error.to_string(),
            status: Some(400_u16),
            kind: None,
            param: Some(String::from("additional_drop_params")),
            code: None,
        })
    })?;
    let value = serde_json::to_value(dropped).map_err(|error| {
        Box::new(
            MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                .into_native(),
        )
    })?;
    serde_json::from_value(value).map_err(|error| {
        Box::new(
            MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                .into_native(),
        )
    })
}

fn additional_drops(
    kwargs: &IndexMap<String, Json>,
) -> Result<Vec<String>, Box<NativeMessagesFailure>> {
    match kwargs.get("additional_drop_params") {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(Json::List(items)) => items
            .iter()
            .map(|item| match item {
                Json::Text(name) => Ok(name.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    Err(Box::new(NativeMessagesFailure {
                        class: String::from("BadRequestError"),
                        message: String::from("the field additional_drop_params must hold strings"),
                        status: Some(400_u16),
                        kind: None,
                        param: Some(String::from("additional_drop_params")),
                        code: None,
                    }))
                }
            })
            .collect(),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Err(Box::new(NativeMessagesFailure {
                class: String::from("BadRequestError"),
                message: String::from("the field additional_drop_params must be a list"),
                status: Some(400_u16),
                kind: None,
                param: Some(String::from("additional_drop_params")),
                code: None,
            }))
        }
    }
}
