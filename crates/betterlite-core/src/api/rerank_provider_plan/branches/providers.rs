use super::super::call::GenericParams;
use super::super::dispatch::value_failure;
use super::super::selection::SelectedConfig;
use betterlite_config::api::rerank_provider_plan::RerankSettings;
use betterlite_error::dispatch::RawException;
use betterlite_models::resolution::ResolvedModel;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
type Chain = (Option<SecretString>, Option<String>);
type Read<T> = Result<T, Box<RawException>>;
const COHERE_BASE: &str = "https://api.cohere.com";
const TOGETHER_BASE: &str = "https://api.together.ai/v1";
const NVIDIA_BASE: &str = "https://ai.api.nvidia.com";
const FIREWORKS_KEYS: [&str; 4] = [
    "FIREWORKS_API_KEY",
    "FIREWORKS_AI_API_KEY",
    "FIREWORKSAI_API_KEY",
    "FIREWORKS_AI_TOKEN",
];
const VOYAGE_KEYS: [&str; 2] = ["VOYAGE_API_KEY", "VOYAGE_AI_API_KEY"];
const INFINITY_BASE_ERROR: &str =
    "Invalid api base. api_base=None. Set in call or via `INFINITY_API_BASE` env var.";
const TOGETHER_KEY_ERROR: &str =
    "TogetherAI API key is required, please set 'TOGETHERAI_API_KEY' in your environment";
const JINA_KEY_ERROR: &str =
    "Jina AI API key is required, please set 'JINA_AI_API_KEY' in your environment";
const NVIDIA_KEY_ERROR: &str =
    "Nvidia NIM API key is required, please set 'NVIDIA_NIM_API_KEY' in your environment";
const HOSTED_VLLM_BASE_ERROR: &str = "api_base must be provided for Hosted VLLM rerank. Set in call or via HOSTED_VLLM_API_BASE env var.";
const DEEPINFRA_BASE_ERROR: &str = "api_base must be provided for Deepinfra rerank. Set in call or via DEEPINFRA_API_BASE env var.";
pub(super) struct Branches<'request> {
    pub(super) provider: &'request str,
    pub(super) model: &'request str,
    pub(super) config: SelectedConfig,
    pub(super) resolved: &'request ResolvedModel,
    pub(super) generic: &'request GenericParams,
    pub(super) settings: &'request RerankSettings,
    pub(super) secrets: &'request LiveSecrets,
}
// Each branch reads a name only after every value before it in LiteLLM's `or` chain came back unset
impl Branches<'_> {
    pub(super) async fn select(&self) -> Read<Chain> {
        match self.provider {
            "cohere" | "litellm_proxy" => self.cohere().await,
            "azure_ai" => Ok((
                self.dynamic_key(),
                self.global_base(Some("AZURE_AI_API_BASE")).await?,
            )),
            "infinity" => self.infinity().await,
            "together_ai" => self.together_ai().await,
            "jina_ai" => self.jina_ai().await,
            "nvidia_nim" => self.nvidia_nim().await,
            "bedrock" => Ok((
                self.dynamic_key(),
                self.global_base(Some("BEDROCK_API_BASE")).await?,
            )),
            "hosted_vllm" => {
                self.required_local(
                    "HOSTED_VLLM_API_KEY",
                    "HOSTED_VLLM_API_BASE",
                    HOSTED_VLLM_BASE_ERROR,
                )
                .await
            }
            "deepinfra" => {
                self.required_local(
                    "DEEPINFRA_API_KEY",
                    "DEEPINFRA_API_BASE",
                    DEEPINFRA_BASE_ERROR,
                )
                .await
            }
            "fireworks_ai" => {
                self.keyed_local(&FIREWORKS_KEYS, "FIREWORKS_AI_API_BASE")
                    .await
            }
            "voyage" => self.keyed_local(&VOYAGE_KEYS, "VOYAGE_API_BASE").await,
            other => self.other(other).await,
        }
    }
    async fn cohere(&self) -> Read<Chain> {
        let key = self.dynamic_key().or_else(|| self.settings.api_key.clone());
        let base = self.global_base(Some("COHERE_API_BASE")).await?;
        Ok((key, base.or_else(|| Some(COHERE_BASE.to_owned()))))
    }
    async fn infinity(&self) -> Read<Chain> {
        let base = self.global_base(Some("INFINITY_API_BASE")).await?;
        let api_base = self.required(base, INFINITY_BASE_ERROR)?;
        // the branch computes a global key and then never sends it
        Ok((self.dynamic_key(), Some(api_base)))
    }
    // the TOGETHERAI_API_KEY read sits between litellm.togetherai_api_key and litellm.api_key
    async fn together_ai(&self) -> Read<Chain> {
        let passed = self
            .dynamic_key()
            .or_else(|| self.settings.togetherai_api_key.clone());
        let key = match passed {
            Some(found) => Some(found),
            None => self
                .read(&["TOGETHERAI_API_KEY"])
                .await?
                .or_else(|| self.settings.api_key.clone()),
        };
        let api_key = self.required(key, TOGETHER_KEY_ERROR)?;
        let base = self.global_base(None).await?;
        Ok((
            Some(api_key),
            base.or_else(|| Some(TOGETHER_BASE.to_owned())),
        ))
    }
    // jina_ai and nvidia_nim raise on a missing key before they read their base name
    async fn jina_ai(&self) -> Read<Chain> {
        let api_key = self.required(self.resolved.api_key.clone(), JINA_KEY_ERROR)?;
        let base = self.global_base(Some("BEDROCK_API_BASE")).await?;
        Ok((Some(api_key), base))
    }
    async fn nvidia_nim(&self) -> Read<Chain> {
        let api_key = self.required(self.resolved.api_key.clone(), NVIDIA_KEY_ERROR)?;
        // the rerank branch ignores the resolved and global bases
        let base = self
            .base_or(
                &[self.generic.api_base.as_deref()],
                Some("NVIDIA_NIM_API_BASE"),
            )
            .await?;
        Ok((Some(api_key), base.or_else(|| Some(NVIDIA_BASE.to_owned()))))
    }
    // `dynamic_api_key or optional_params.api_key or get_secret_str(KEY...)`, then the base chain
    async fn keyed_local(&self, key_names: &[&str], base_name: &str) -> Read<Chain> {
        let key = match self.dynamic_key() {
            Some(found) => Some(found),
            None => self.read(key_names).await?,
        };
        let base = self.local_base(Some(base_name)).await?;
        Ok((key, base))
    }
    // hosted_vllm and deepinfra read the key name, then the base name, and raise without a base after both
    async fn required_local(&self, key_name: &str, base_name: &str, error: &str) -> Read<Chain> {
        let (key, base) = self.keyed_local(&[key_name], base_name).await?;
        let api_base = self.required(base, error)?;
        Ok((key, Some(api_base)))
    }
    async fn other(&self, other: &str) -> Read<Chain> {
        if self.config == SelectedConfig::Cohere || self.config == SelectedConfig::CohereV2 {
            let unsupported = format!("Unsupported provider: {other}");
            return Err(Box::new(value_failure(&unsupported, self.model, other)));
        }
        Ok((self.dynamic_key(), self.local_base(None).await?))
    }
    fn dynamic_key(&self) -> Option<SecretString> {
        self.resolved
            .api_key
            .clone()
            .or_else(|| self.generic.api_key.clone())
    }
    fn required<T>(&self, value: Option<T>, error: &str) -> Read<T> {
        value.map_or_else(
            || Err(Box::new(value_failure(error, self.model, self.provider))),
            Ok,
        )
    }
    // `dynamic_api_base or optional_params.api_base or litellm.api_base or get_secret(NAME)`
    async fn global_base(&self, name: Option<&str>) -> Read<Option<String>> {
        let passed = [
            self.resolved.api_base.as_deref(),
            self.generic.api_base.as_deref(),
            self.settings.api_base.as_deref(),
        ];
        self.base_or(&passed, name).await
    }
    // `dynamic_api_base or optional_params.api_base or get_secret_str(NAME)`
    async fn local_base(&self, name: Option<&str>) -> Read<Option<String>> {
        let passed = [
            self.resolved.api_base.as_deref(),
            self.generic.api_base.as_deref(),
        ];
        self.base_or(&passed, name).await
    }
    async fn base_or(&self, passed: &[Option<&str>], name: Option<&str>) -> Read<Option<String>> {
        match (first_text(passed), name) {
            (Some(base), _) => Ok(Some(base)),
            (None, Some(variable)) => Ok(self
                .read(&[variable])
                .await?
                .map(|value| value.expose_secret().to_owned())),
            (None, None) => Ok(None),
        }
    }
    // a lookup error raises inside rerank's try block, so it reaches the except block as a ValueError would
    async fn read(&self, names: &[&str]) -> Read<Option<SecretString>> {
        self.secrets
            .first_str(names)
            .await
            .map_err(|error| Box::new(value_failure(&error.to_string(), self.model, self.provider)))
    }
}
fn first_text(values: &[Option<&str>]) -> Option<String> {
    values
        .iter()
        .copied()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}
