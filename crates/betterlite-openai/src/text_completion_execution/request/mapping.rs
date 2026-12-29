use betterlite_context::non_default_params::{Params, filters::apply_openai_param_overrides};
use betterlite_models::{
    fireworks_catalog_metadata::{Catalog, MODEL_COST_KEY_PREFIX},
    params::{
        CallType, ParameterError, ParameterPolicy, classification::CHAT_STANDARD_PARAMETER_NAMES,
        map_listed_parameters,
    },
};
use serde_json::Value;

use super::{CompletionFailure, DropParams, Object, Parameters, UNSET_TYPE, convert, invalid};
use crate::agent_and_diffusion_hosts::inception_fim::{
    InceptionTextCompletionConfig, SUPPORTED_PARAMS as FIM,
};
use crate::fireworks_ai_chat_params::{
    mapping::map_openai_params, supported::supported_openai_params,
};
use crate::openai_base_config::{ConfigFamily, Headers, OpenAiConfig, OpenAiSettings};
use crate::text_completion_policy::SUPPORTED_PARAMS;
use crate::together_ai_chat::{OptionMapping, TogetherAiChatConfig};

mod tests;

impl Parameters<'_> {
    pub(super) async fn map(
        &self,
        mut input: Params,
        drop_params: DropParams,
        allowed: &[String],
    ) -> Result<Params, CompletionFailure> {
        let policy = ParameterPolicy {
            drop_params: drop_params.global || drop_params.request,
            additional_drop_params: Vec::new(),
            allowed_openai_params: [self.supported.as_slice(), allowed].concat(),
        };
        let model = self.model;
        let mut reader = self.capabilities;
        let mut mapped = Object::new();
        let mut check = |names: &[&'static str]| self.validate(&mut input, names, &policy);
        match self.provider {
            "fireworks_ai" => {
                let catalog = self.fireworks();
                check(&supported_openai_params(&mut reader, &catalog, model).await)?;
                let pairs: Vec<_> = convert::<Object, _>(&input)?.into_iter().collect();
                map_openai_params(&mut reader, &catalog, model, &pairs, &mut mapped)
                    .await
                    .map_err(invalid)?;
            }
            "together_ai" => {
                mapped = self.together(&mut input, drop_params, &policy)?;
            }
            "text-completion-inception" => {
                check(FIM)?;
                InceptionTextCompletionConfig::map_params(&convert(&input)?, &mut mapped);
            }
            "text-completion-openai" => {
                check(&SUPPORTED_PARAMS)?;
                return Ok(input);
            }
            _ => return Ok(input),
        }
        let options = convert(&mapped)?;
        Ok(apply_openai_param_overrides(options, &mut input, allowed))
    }

    fn together(
        &self,
        input: &mut Params,
        drop_params: DropParams,
        policy: &ParameterPolicy,
    ) -> Result<Object, CompletionFailure> {
        let config = TogetherAiChatConfig {
            base: OpenAiConfig {
                family: ConfigFamily::Other,
                api_key: None,
                headers: Headers::new(),
                settings: OpenAiSettings::default(),
            },
        };
        let model = self.model;
        let reader = self.capabilities;
        let names = config.supported_params(model, self.catalog, reader);
        self.validate(input, &names, policy)?;
        let mut mapped = Object::new();
        let mapping = OptionMapping {
            model,
            non_default_params: &convert(input)?,
            optional_params: &mut mapped,
            catalog: self.catalog,
            drop_params,
        };
        config.map_openai_params(mapping, reader).map_err(invalid)?;
        Ok(mapped)
    }

    fn fireworks(&self) -> Catalog {
        self.capabilities
            .entries
            .iter()
            .filter(|(key, _)| key.starts_with(MODEL_COST_KEY_PREFIX) || key.as_str() == self.model)
            .map(|(key, entry)| (key.clone(), entry.fields.clone()))
            .collect()
    }

    fn validate(
        &self,
        input: &mut Params,
        names: &[&'static str],
        policy: &ParameterPolicy,
    ) -> Result<(), CompletionFailure> {
        // The text SDK accepts an integer logprobs and consumes max_retries separately.
        let mut fields: Object = convert(input)?;
        fields.remove("max_retries");
        if let Some(count) = fields.get_mut("logprobs") {
            *count = Value::Bool(true);
        }
        let chat = serde_json::from_value(Value::Object(fields)).map_err(invalid)?;
        let call = CallType::ChatCompletion;
        // The gateway uses the config directly. Fireworks additionally resolves router family aliases.
        let listed = if self.supported.is_empty() || self.provider == "fireworks_ai" {
            names
        } else {
            &[]
        };
        let result = map_listed_parameters(listed, self.model, call, &chat, policy)
            .map_err(|error| refusal(error, self.provider))?;
        for key in result.dropped_fields {
            input.remove(&key);
        }
        if matches!(self.provider, "fireworks_ai" | "text-completion-inception")
            && input.contains_key("max_completion_tokens")
        {
            input.remove("max_tokens");
        }
        Ok(())
    }
}

fn refusal(error: ParameterError, provider: &str) -> CompletionFailure {
    let ParameterError::Unsupported { model, mut names } = error else {
        return invalid(error);
    };
    let order = CHAT_STANDARD_PARAMETER_NAMES;
    names.sort_by_key(|name| order.iter().position(|key| *key == name));
    let listed = format!("'{}'", names.join("', '"));
    CompletionFailure::new(
        400,
        Some(UNSET_TYPE),
        format!(
            "litellm.UnsupportedParamsError: {provider} does not support parameters: [{listed}], for model={model}. To drop these, set `litellm.drop_params=True` or for proxy:\n\n`litellm_settings:\n drop_params: true`\n. \n If you want to use these params dynamically send allowed_openai_params=[{listed}] in your request."
        ),
    )
}
