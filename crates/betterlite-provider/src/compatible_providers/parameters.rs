use super::error::BindingError;
use crate::prepared::body::convert;
use crate::regional_host_dispatch::compatible_gateway::StandardParameters;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::agent_and_diffusion_hosts::{AgentHost, gradient::GradientAiConfig};
use betterlite_openai::bytez_wire::params as bytez;
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::deepinfra::chat as deepinfra;
use betterlite_openai::deepseek_chat::options as deepseek;
use betterlite_openai::host_model_identity::SUPPORTED_OPENAI_PARAMS;
use betterlite_openai::hosted_chat_options::{
    baseten, cerebras, featherless, map_renaming_token_limit,
};
use betterlite_openai::json_provider_policy::{ChatCapabilities, ChatPolicy};
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, Object as OpenAiObject, OpenAiConfig,
};
use betterlite_openai::reasoning_models::DropParams;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;

// These registry records carry no param_mappings, and LiteLLM's own config for them is OpenAILikeChatConfig,
// which replaces max_completion_tokens with max_tokens.
const OPENAI_LIKE_FALLBACK_PROVIDERS: [ProviderId; 4] = [
    ProviderId::Abliteration,
    ProviderId::Aihubmix,
    ProviderId::Gmi,
    ProviderId::Veniceai,
];

pub(super) struct Parameters<'call> {
    pub provider: ProviderId,
    pub model: &'call str,
    pub parent: &'call OpenAiConfig,
    pub catalog: &'call CatalogCapabilities,
    pub json: Option<&'call ChatPolicy>,
    pub capabilities: ChatCapabilities,
    pub supports_vision: bool,
}

impl Parameters<'_> {
    pub(super) fn supported(&self) -> Vec<&'static str> {
        let parent = self.parent.supported_params(self.model, self.catalog);
        if let Some(json) = self.json {
            let supported = json.supported_params(&parent, self.capabilities);
            let mut candidates = parent;
            candidates.push("reasoning_effort");
            candidates.retain(|name| supported.iter().any(|entry| entry == name));
            candidates.dedup();
            return candidates;
        }
        if self.provider == ProviderId::Deepseek {
            return deepseek::supported_openai_params(self.model, self.parent, self.catalog);
        }
        if self.provider == ProviderId::Deepinfra {
            return deepinfra::supported_openai_params(self.capabilities.supports_reasoning);
        }
        if self.provider == ProviderId::Cerebras {
            return cerebras::supported_params(self.capabilities.supports_reasoning);
        }
        let listed = [
            (ProviderId::Baseten, baseten::SUPPORTED_PARAMS),
            (ProviderId::Bytez, &bytez::SUPPORTED_OPENAI_PARAMS),
            (ProviderId::FeatherlessAi, featherless::SUPPORTED_PARAMS),
            (ProviderId::Compactifai, SUPPORTED_OPENAI_PARAMS),
        ];
        if let Some((_, names)) = listed
            .iter()
            .find(|(provider, _)| *provider == self.provider)
        {
            return names.to_vec();
        }
        super::execution::agent(self.provider)
            .and_then(AgentHost::supported_params)
            .map_or(parent, <[&str]>::to_vec)
    }

    pub(super) fn map(&self, listed: &StandardParameters) -> Result<Object, BindingError> {
        let requested: Object = convert(&listed.standard)?;
        let mut mapped = Object::new();
        if let Some(json) = self.json {
            let supported = json.supported_params(
                &self.parent.supported_params(self.model, self.catalog),
                self.capabilities,
            );
            json.map_params(&requested, &mut mapped, &supported)?;
            if OPENAI_LIKE_FALLBACK_PROVIDERS.contains(&self.provider)
                && let Some(value) = mapped.shift_remove("max_completion_tokens")
            {
                mapped.insert(String::from("max_tokens"), value);
            }
        } else if self.provider == ProviderId::Bytez {
            mapped = bytez::map_openai_params(&requested, Object::new(), listed.call_drop)?;
        } else if self.provider == ProviderId::Deepseek {
            deepseek::map_openai_params(
                self.model,
                &requested,
                &mut mapped,
                self.parent,
                self.catalog,
            );
        } else if self.provider == ProviderId::Deepinfra {
            deepinfra::map_openai_params(deepinfra::MapRequest {
                model: self.model,
                non_default_params: &requested,
                optional_params: &mut mapped,
                drop_params: DropParams {
                    global: false,
                    request: listed.call_drop,
                },
                minimum_temperature: 0.0001_f64,
                supports_reasoning: self.capabilities.supports_reasoning,
            })?;
        } else {
            self.map_host(listed, &mut mapped)?;
        }
        mapped.extend(listed.provider_fields.clone());
        Ok(mapped)
    }

    fn map_host(
        &self,
        listed: &StandardParameters,
        output: &mut Object,
    ) -> Result<(), BindingError> {
        let input = convert(&listed.standard)?;
        if self.provider == ProviderId::GradientAi {
            let mut mapped = OpenAiObject::new();
            GradientAiConfig::map_params(&input, &mut mapped, listed.call_drop)?;
            *output = convert(mapped)?;
            return Ok(());
        }
        let mut mapped = IndexMap::new();
        if self.provider == ProviderId::FeatherlessAi {
            featherless::map_openai_params(
                &input,
                &mut mapped,
                featherless::DropParams {
                    argument: listed.call_drop,
                    global: false,
                },
            )?;
        } else if matches!(self.provider, ProviderId::Baseten | ProviderId::Cerebras) {
            map_renaming_token_limit(&input, &mut mapped, &self.supported());
        } else {
            *output = self.map_parent(listed)?;
            return Ok(());
        }
        *output = convert(mapped)?;
        Ok(())
    }

    fn map_parent(&self, listed: &StandardParameters) -> Result<Object, BindingError> {
        let mut plain = OpenAiObject::new();
        let generic = matches!(
            self.provider,
            ProviderId::Aiml
                | ProviderId::Datarobot
                | ProviderId::Empower
                | ProviderId::Friendliai
                | ProviderId::Galadriel
                | ProviderId::Gdc
                | ProviderId::Github
                | ProviderId::Inception
                | ProviderId::LambdaAi
                | ProviderId::OpenaiLike
        );
        ChatParams {
            config: self.parent,
            catalog: self.catalog,
            replace_max_completion_tokens: generic,
        }
        .map(self.model, &listed.standard, &mut plain);
        Ok(convert(plain)?)
    }
}
