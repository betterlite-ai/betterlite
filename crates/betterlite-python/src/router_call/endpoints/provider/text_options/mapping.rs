use super::{
    EndpointError, FIM, GenericError, Object, Params, RequestMap, SUPPORTED_PARAMS, TextSession,
    convert, names,
};
use crate::images::error::context;
use betterlite_context::non_default_params::{
    filters::apply_openai_param_overrides, names::PROVIDER_UNVALIDATED_PARAMS,
};
use betterlite_error::error::ErrorClass;
use betterlite_models::call_helpers::drop_params::{drop_params_env_flag, normalize_drop_params};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_openai::agent_and_diffusion_hosts::inception_fim::InceptionTextCompletionConfig;
use betterlite_openai::fireworks_ai_chat_params::{
    mapping::map_openai_params, supported::supported_openai_params,
};
use betterlite_openai::openai_base_config::{ConfigFamily, Headers, OpenAiConfig, OpenAiSettings};
use betterlite_openai::reasoning_models::DropParams;
use betterlite_openai::together_ai_chat::{OptionMapping, TogetherAiChatConfig};

pub(super) async fn map(
    mut input: Params,
    fields: &RequestMap,
    provider: &str,
    model: &str,
    session: &TextSession,
) -> Result<Params, GenericError> {
    let global = session.environment.get("LITELLM_DROP_PARAMS");
    let drop_params = DropParams {
        global: drop_params_env_flag(global.map(String::as_str)).enabled,
        request: normalize_drop_params(fields.get("drop_params")) == Some(true),
    };
    let allowed = names(fields, "allowed_openai_params")?;
    let mut validate = |params: &[&str]| check(&mut input, params, &allowed, provider, drop_params);
    let mut mapped = Object::new();
    match provider {
        "fireworks_ai" => {
            let mut reader = session.catalog.as_ref();
            let catalog = Catalog::new();
            validate(&supported_openai_params(&mut reader, &catalog, model).await)?;
            let options: Object = convert(&input)?;
            let pairs = options.into_iter().collect::<Vec<_>>();
            map_openai_params(&mut reader, &catalog, model, &pairs, &mut mapped)
                .await
                .map_err(EndpointError::Invalid)?;
        }
        "together_ai" => mapped = together(&mut input, session, model, drop_params, &allowed)?,
        "text-completion-inception" => {
            validate(FIM)?;
            InceptionTextCompletionConfig::map_params(&convert(&input)?, &mut mapped);
        }
        "text-completion-openai" => {
            validate(&SUPPORTED_PARAMS)?;
            return Ok(input);
        }
        _ => return Ok(input),
    }
    let result = convert(&mapped)?;
    Ok(apply_openai_param_overrides(result, &mut input, &allowed))
}

fn together(
    input: &mut Params,
    session: &TextSession,
    model: &str,
    drop_params: DropParams,
    allowed: &[String],
) -> Result<Object, GenericError> {
    let config = TogetherAiChatConfig {
        base: OpenAiConfig {
            family: ConfigFamily::Other,
            api_key: None,
            headers: Headers::new(),
            settings: OpenAiSettings::default(),
        },
    };
    let capabilities = session.catalog.as_ref();
    let catalog = &session.capabilities;
    let supported = config.supported_params(model, catalog, capabilities);
    check(input, &supported, allowed, "together_ai", drop_params)?;
    let mut mapped = Object::new();
    let mapping = OptionMapping {
        model,
        non_default_params: &convert(input)?,
        optional_params: &mut mapped,
        catalog,
        drop_params,
    };
    config
        .map_openai_params(mapping, capabilities)
        .map_err(|error| GenericError::from(error.class()))?;
    Ok(mapped)
}

fn check(
    input: &mut Params,
    supported: &[&str],
    allowed: &[String],
    provider: &str,
    drop_params: DropParams,
) -> Result<(), GenericError> {
    let unsupported = |name: &String, value: &mut JsonValue| {
        let default_count =
            name == "n" && matches!(value, JsonValue::Number(count) if count.as_i64() == Some(1));
        !(default_count
            || supported.contains(&name.as_str())
            || allowed.contains(name)
            || PROVIDER_UNVALIDATED_PARAMS.contains(&name.as_str()))
    };
    for (name, _) in input.extract_if(.., unsupported) {
        if drop_params.global || drop_params.request {
            continue;
        }
        let message = format!("betterlite does not support the {name} text completion parameter");
        let details = Box::new(context(message, None, Some(provider.to_owned())));
        return Err(GenericError::from(ErrorClass::UnsupportedParams(details)));
    }
    Ok(())
}
