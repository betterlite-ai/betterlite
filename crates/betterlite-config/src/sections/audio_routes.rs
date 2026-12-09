use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

pub const AUDIO_SPEECH_CHUNK_SIZE_ENV: &str = "AUDIO_SPEECH_CHUNK_SIZE";
pub const DEFAULT_AUDIO_SPEECH_CHUNK_SIZE: usize = 8192;

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    // A skipped marker keeps this environment-only section a YAML mapping.
    #[serde(skip)]
    _environment: (),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub audio_speech_chunk_size: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            audio_speech_chunk_size: DEFAULT_AUDIO_SPEECH_CHUNK_SIZE,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let configured = betterlite_env::number::<usize>(
            AUDIO_SPEECH_CHUNK_SIZE_ENV,
            &lookup
                .lookup(AUDIO_SPEECH_CHUNK_SIZE_ENV)
                .unwrap_or_default(),
        )?;
        let chunk_size = match configured {
            Some(0) => {
                return Err(ConfigError::InvalidScalar {
                    path: AUDIO_SPEECH_CHUNK_SIZE_ENV.to_owned(),
                    value: false,
                });
            }
            Some(size) => size,
            None => DEFAULT_AUDIO_SPEECH_CHUNK_SIZE,
        };
        Ok(Settings {
            audio_speech_chunk_size: chunk_size,
        })
    }
}
