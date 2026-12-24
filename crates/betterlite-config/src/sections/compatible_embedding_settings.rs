use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::openai_like_settings;
use secrecy::SecretString;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

// litellm.api_base, litellm.api_key, litellm.openai_like_key and litellm.cometapi_key, supplied by the dispatch
#[derive(Debug, Clone, Default)]
pub struct Globals {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub openai_like_key: Option<SecretString>,
    pub cometapi_key: Option<SecretString>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub openai_like: openai_like_settings::Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingFamily {
    OpenAiLike,
}

#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
}

impl Settings {
    // a supplied value wins even when empty; only absence falls through the globals to the env-backed sections
    #[must_use]
    pub fn identity(
        &self,
        family: EmbeddingFamily,
        globals: &Globals,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> Identity {
        let supplied_base = api_base
            .map(str::to_owned)
            .or_else(|| globals.api_base.clone());
        let supplied_key = api_key.cloned();
        match family {
            EmbeddingFamily::OpenAiLike => Identity {
                api_base: supplied_base.or_else(|| self.openai_like.api_base.clone()),
                api_key: supplied_key
                    .or_else(|| globals.api_key.clone())
                    .or_else(|| globals.openai_like_key.clone())
                    .or_else(|| self.openai_like.api_key.clone()),
            },
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let openai_like = openai_like_settings::Raw::default().convert(lookup)?;
        Ok(Settings { openai_like })
    }
}
