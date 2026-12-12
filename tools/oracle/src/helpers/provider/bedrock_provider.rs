mod tests;
use betterlite_bedrock::model_routes::{BedrockRoute, ParamMap};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_provider::bedrock_dispatch::{
    BedrockChat, Call, Globals, compose, legacy, messages,
};
use betterlite_provider::bedrock_dispatch_contract::BedrockPlanRequest;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model: String,
    provider: String,
    params: ParamMap,
    drops: Vec<String>,
}

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        if input.provider == "messages" {
            let native = messages(&input.model).or_value_error()?;
            return Ok(json!(native.map(|binding| binding.tag.class_name())));
        }
        let mut settings = AwsSettings::default();
        let mut client = (input.provider == "legacy").then_some(|| Ok(frozen()));
        if client.is_some() {
            settings.secret_access_key = Some(SecretString::from("prior"));
        }
        legacy::extract(&mut client, &mut settings).or_value_error()?;
        let catalog = CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        };
        let result = compose(request(input), &Globals::default(), &catalog).or_value_error()?;
        if input.provider == "config" {
            return Ok(json!(result.tag.class_name()));
        }
        let extra = result.route == BedrockRoute::Converse;
        Ok(json!({
            "model":result.model,"shared":result.shared_session,"config":result.explicit_config,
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
    let provider = match input.provider.as_str() {
        "amazon_nova" => BedrockChat::Nova,
        "bedrock_mantle" => BedrockChat::Mantle,
        _ => BedrockChat::Runtime,
    };
    let plan = BedrockPlanRequest {
        model: input.model.clone(),
        request_params: input.params.clone(),
        additional_drop_params: input.drops.clone(),
        ..BedrockPlanRequest::default()
    };
    Call {
        plan,
        provider,
        stream: true,
        headers: [("x-merged".to_owned(), "value".to_owned())]
            .into_iter()
            .collect(),
        ..Call::default()
    }
}
