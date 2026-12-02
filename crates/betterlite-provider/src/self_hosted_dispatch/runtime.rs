use std::collections::BTreeMap;
use std::fmt;

use betterlite_config::sections::compatible_embedding_settings;
use betterlite_config::sections::self_hosted_dispatch::Settings as SectionSettings;
use betterlite_config::types::Config;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

// One server's self-hosted settings, environment and redactor, built once and shared by every deployment.
pub struct SelfHostedRuntime {
    pub(crate) settings: SectionSettings,
    pub(crate) compatible: compatible_embedding_settings::Settings,
    pub(crate) globals: compatible_embedding_settings::Globals,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) redactor: Redactor,
    // general_settings.always_include_stream_usage, which the chat route's stream usage policy and its text cleanup read
    pub always_include_stream_usage: Option<bool>,
}

// The redactor stays out of the Debug text, as RegionalRuntime's does.
impl fmt::Debug for SelfHostedRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelfHostedRuntime").finish_non_exhaustive()
    }
}

impl SelfHostedRuntime {
    pub fn new(
        config: &Config,
        environment: BTreeMap<String, String>,
    ) -> Result<Self, SelfHostedRuntimeError> {
        let settings = config.sections.self_hosted_dispatch.clone();
        let globals = compatible_embedding_settings::Globals {
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_like_key: None,
            cometapi_key: None,
        };
        Ok(Self {
            settings,
            compatible: config.sections.compatible_embedding_settings.clone(),
            globals,
            environment,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            always_include_stream_usage: config.sections.pre_call.always_include_stream_usage,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SelfHostedRuntimeError {
    #[error(transparent)]
    Redact(#[from] RedactionError),
}
