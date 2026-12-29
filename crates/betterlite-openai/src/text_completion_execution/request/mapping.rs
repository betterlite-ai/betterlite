use betterlite_context::non_default_params::{Params, filters::apply_openai_param_overrides};
use betterlite_models::fireworks_catalog_metadata::{Catalog, MODEL_COST_KEY_PREFIX};
use betterlite_models::params::{CallType, ParameterPolicy, map_listed_parameters};

use super::super::Value;
use super::{CompletionFailure, DropParams, Error, INVALID_TYPE, JsonValue, Object, Parameters};
use super::{FIM_PARAMS, ProviderId, TEXT_PARAMS, check_size, convert, refusal};
use crate::agent_and_diffusion_hosts::inception_fim::InceptionTextCompletionConfig;
use crate::fireworks_ai_chat_params::mapping::map_openai_params;
use crate::fireworks_ai_chat_params::supported::supported_openai_params;
use crate::openai_base_config::{ConfigFamily, Headers, OpenAiConfig, OpenAiSettings};
use crate::text_completion_policy::{TextCompletionProviderTag as Tag, select_completion_provider};
use crate::together_ai_chat::{OptionMapping, TogetherAiChatConfig};

mod tests;

impl Parameters<'_> {
    pub(super) async fn map(
        &self,
        mut input: Params,
        drop_params: DropParams,
        allowed: &[String],
    ) -> Result<Params, Error> {
        let policy = ParameterPolicy {
            drop_params: drop_params.global || drop_params.request,
            additional_drop_params: Vec::new(),
            allowed_openai_params: [self.supported.as_slice(), allowed].concat(),
        };
        let model = self.model;
        let mut reader = self.capabilities;
        let mut mapped = Object::new();
        let mut check = |names: &[&'static str]| self.validate(&mut input, names, &policy);
        match select_completion_provider(self.provider) {
            Tag::FireworksAi => {
                let catalog = self.fireworks();
                let mut names = supported_openai_params(&mut reader, &catalog, model).await;
                if let Some(base) = self.base_model {
                    names.extend(supported_openai_params(&mut reader, &catalog, base).await);
                }
                check(&names)?;
                let pairs: Vec<_> = convert::<Object, _>(&input)?.into_iter().collect();
                map_openai_params(&mut reader, &catalog, model, &pairs, &mut mapped)
                    .await
                    .map_err(|error| {
                        let status = error.status_code().unwrap_or(500);
                        CompletionFailure::new(status, None, error.to_string())
                    })?;
            }
            Tag::TogetherAi => mapped = self.together(&mut input, drop_params, &policy)?,
            Tag::TextCompletionInception => {
                check(FIM_PARAMS)?;
                InceptionTextCompletionConfig::map_params(&convert(&input)?, &mut mapped);
            }
            Tag::OpenAi => {
                check(&TEXT_PARAMS)?;
                return Ok(input);
            }
        }
        let options = convert(&mapped)?;
        Ok(apply_openai_param_overrides(options, &mut input, allowed))
    }

    fn together(
        &self,
        input: &mut Params,
        drop_params: DropParams,
        policy: &ParameterPolicy,
    ) -> Result<Object, Error> {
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
        let mut names = config.supported_params(model, self.catalog, reader);
        if let Some(base) = self.base_model {
            names.extend(config.supported_params(base, self.catalog, reader));
        }
        self.validate(input, &names, policy)?;
        let mut mapped = Object::new();
        let mapping = OptionMapping {
            model,
            non_default_params: &convert(input)?,
            optional_params: &mut mapped,
            catalog: self.catalog,
            drop_params,
        };
        config.map_openai_params(mapping, reader)?;
        Ok(mapped)
    }

    fn fireworks(&self) -> Catalog {
        let exact = |name: &str| name == self.model || self.base_model == Some(name);
        self.capabilities
            .entries
            .iter()
            .filter(|(key, _)| key.starts_with(MODEL_COST_KEY_PREFIX) || exact(key))
            .map(|(key, entry)| (key.clone(), entry.fields.clone()))
            .collect()
    }

    fn validate(
        &self,
        input: &mut Params,
        names: &[&'static str],
        policy: &ParameterPolicy,
    ) -> Result<(), Error> {
        let mut fields: Object = convert(input)?;
        fields.remove("max_retries");
        if let Some(count) = fields.get_mut("logprobs") {
            *count = Value::Bool(true);
        }
        let chat = serde_json::from_value(Value::Object(fields))
            .map_err(|error| CompletionFailure::new(400, INVALID_TYPE, error.to_string()))?;
        let use_config = self.supported.is_empty() || self.provider == ProviderId::FireworksAi;
        let listed = if use_config { names } else { &[] };
        let call = CallType::ChatCompletion;
        let result =
            map_listed_parameters(listed, self.model, call, &chat, policy).map_err(refusal)?;
        for key in result.dropped_fields {
            input.remove(&key);
        }
        let tag = select_completion_provider(self.provider);
        let shared_limit = matches!(tag, Tag::FireworksAi | Tag::TextCompletionInception);
        if shared_limit && input.contains_key("max_completion_tokens") {
            input.remove("max_tokens");
        }
        Ok(())
    }
}

pub(super) fn names(fields: &Params, key: &str) -> Result<Option<Vec<String>>, CompletionFailure> {
    if let Some(JsonValue::Array(items)) = fields.get(key) {
        let lengths = items.iter().map(|item| {
            let JsonValue::Text(text) = item else {
                return usize::MAX;
            };
            text.len()
        });
        check_size(key, lengths)?;
    }
    convert(&fields.get(key))
}
