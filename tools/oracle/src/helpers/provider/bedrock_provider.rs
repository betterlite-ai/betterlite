mod tests;
use betterlite_bedrock::model_routes::{BedrockRoute, ParamMap, ParamValue};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_provider::bedrock_dispatch::{
    BedrockChat, Call, Globals, compose, legacy, messages,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) struct Op;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Provider {
    Bedrock,
    BedrockMantle,
    AmazonNova,
    Config,
    Legacy,
    Messages,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model: String,
    provider: Provider,
    params: ParamMap,
    drops: Vec<String>,
}

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        if input.provider == Provider::Messages {
            let native = messages(&input.model).or_value_error()?;
            return Ok(json!(native.map(|binding| binding.tag.class_name())));
        }
        let mut settings = AwsSettings::default();
        let mut client = (input.provider == Provider::Legacy).then_some(|| Ok(frozen()));
        if client.is_some() {
            settings.secret_access_key = Some(SecretString::from("prior"));
        }
        legacy::extract(&mut client, &mut settings).or_value_error()?;
        let catalog = CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        };
        let result = compose(request(input), &Globals::default(), &catalog).or_value_error()?;
        if input.provider == Provider::Config {
            return Ok(json!(result.tag.class_name()));
        }
        let extra = result.route == BedrockRoute::Converse;
        Ok(json!({
            "model":result.model,"shared":result.shared_session.0,"config":result.explicit_config.0,
            "extra":extra,"headers":!extra && !result.headers.is_empty(),"base":result.api_base,
            "access":settings.access_key_id.as_ref().map(ExposeSecret::expose_secret),
            "secret":settings.secret_access_key.as_ref().map(ExposeSecret::expose_secret),
            "token":settings.session_token.as_ref().map(ExposeSecret::expose_secret),
            "region":settings.region_name,"client_left":client.is_some()
        }))
    }
}

fn frozen() -> legacy::Frozen {
    legacy::Frozen {
        access_key: Some(SecretString::from("frozen")),
        secret_key: Some(SecretString::from("")),
        token: Some(SecretString::from("session")),
        region: Some("us-west-2".to_owned()),
    }
}
fn request(input: &Input) -> Call {
    let mut call = Call::default();
    call.headers
        .insert("x-merged".to_owned(), "value".to_owned());
    call.provider = match input.provider {
        Provider::AmazonNova => BedrockChat::Nova,
        Provider::BedrockMantle => BedrockChat::Mantle,
        Provider::Config | Provider::Bedrock | Provider::Legacy | Provider::Messages => {
            BedrockChat::Runtime
        }
    };
    call.plan.model.clone_from(&input.model);
    if let Some(ParamValue::Text(base)) = input.params.get("api_base") {
        call.plan.api_base = Some(base.clone());
    }
    if let Some(ParamValue::Text(region)) = input.params.get("aws_region_name") {
        call.plan.aws_region_name = Some(region.clone());
    }
    call.plan.request_params.clone_from(&input.params);
    call.plan.additional_drop_params.clone_from(&input.drops);
    call.stream = true;
    call
}
