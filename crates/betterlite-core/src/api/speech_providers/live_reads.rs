use std::collections::BTreeMap;

use betterlite_config::types::{GeneralSettings, LiteLlmParams};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::deepgram::transcription::request::{API_BASE_VARIABLE, API_KEY_VARIABLE};
use crate::api::polly::speech::region::{AWS_REGION, AWS_REGION_NAME};
use crate::api::speech_call::error::SpeechCallError;

#[derive(Clone, Copy)]
pub enum AudioProvider {
    ElevenLabsSpeech,
    ElevenLabsTranscription,
    Deepgram,
    Soniox,
    AwsPolly,
}

pub struct CallValues<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
    pub settings_keys: [Option<&'call SecretString>; 2],
    pub explicit_region: bool,
}

impl AudioProvider {
    fn names(self, call: &CallValues<'_>) -> [Option<&'static str>; 2] {
        let missing_key = call
            .api_key
            .is_none_or(|key| key.expose_secret().is_empty());
        let missing_base = call.api_base.is_none_or(str::is_empty);
        match self {
            Self::ElevenLabsSpeech => {
                let no_settings = call
                    .settings_keys
                    .iter()
                    .flatten()
                    .all(|key| key.expose_secret().is_empty());
                [
                    (missing_key && no_settings).then_some(LiteLlmParams::API_KEY_VAR),
                    missing_base.then_some(LiteLlmParams::API_BASE_VAR),
                ]
            }
            Self::ElevenLabsTranscription => [
                missing_key.then_some(LiteLlmParams::API_KEY_VAR),
                call.api_base
                    .is_none()
                    .then_some(LiteLlmParams::API_BASE_VAR),
            ],
            Self::Deepgram => [
                missing_key.then_some(API_KEY_VARIABLE),
                call.api_base.is_none().then_some(API_BASE_VARIABLE),
            ],
            Self::Soniox => [
                missing_key.then_some(GeneralSettings::API_KEY_VAR),
                missing_base.then_some(GeneralSettings::API_BASE_VAR),
            ],
            Self::AwsPolly if call.explicit_region => [None, None],
            Self::AwsPolly => [Some(AWS_REGION_NAME), Some(AWS_REGION)],
        }
    }

    #[must_use]
    pub fn lookup_failure(self, call: &CallValues<'_>, error: &SecretLookupError) -> String {
        format!(
            "reading {} failed: {error}",
            self.names(call)
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" or ")
        )
    }
}

pub(super) async fn lookup(
    secrets: &LiveSecrets,
    names: &[&str],
) -> Result<Option<SecretString>, SpeechCallError> {
    let adapted = manager::http_reader(secrets);
    adapted
        .as_ref()
        .unwrap_or(secrets)
        .first_str(names)
        .await
        .map_err(|source| SpeechCallError::Internal {
            message: format!("reading {} failed: {source}", names.join(" or ")),
        })
}

pub async fn provider_answers(
    provider: AudioProvider,
    call: &CallValues<'_>,
    secrets: &LiveSecrets,
) -> Result<BTreeMap<String, String>, SecretLookupError> {
    let mut answers = BTreeMap::new();
    for name in provider.names(call).into_iter().flatten() {
        let adapted = manager::http_reader(secrets);
        let reader = adapted.as_ref().unwrap_or(secrets);
        let value = match provider {
            AudioProvider::AwsPolly => reader.secret_if_text(name).await?,
            AudioProvider::ElevenLabsSpeech
            | AudioProvider::ElevenLabsTranscription
            | AudioProvider::Deepgram
            | AudioProvider::Soniox => reader
                .secret_str(name)
                .await?
                .map(|text| text.expose_secret().to_owned()),
        };
        if let Some(text) = value {
            answers.insert(name.to_owned(), text);
        }
    }
    Ok(answers)
}

mod manager;
