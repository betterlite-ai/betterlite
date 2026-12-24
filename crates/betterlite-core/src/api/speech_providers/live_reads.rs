use std::collections::BTreeMap;
use std::iter;

use betterlite_config::providers::elevenlabs::{
    API_BASE_VAR as ELEVENLABS_BASE, API_KEY_VAR as ELEVENLABS_KEY,
};
use betterlite_config::providers::soniox::{
    API_BASE_VAR as SONIOX_BASE, API_KEY_VAR as SONIOX_KEY,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::deepgram::transcription::request::{
    API_BASE_VARIABLE as DEEPGRAM_BASE, API_KEY_VARIABLE as DEEPGRAM_KEY,
};
use crate::api::polly::speech::region::{REGION_NAME_VARIABLE, REGION_VARIABLE};

#[derive(Clone, Copy, Debug)]
pub enum AudioProvider {
    ElevenLabsSpeech,
    ElevenLabsTranscription,
    Deepgram,
    Soniox,
    AwsPolly,
}

// the call's own values; a set one stops LiteLLM's chain before the name it covers
pub struct CallValues<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
    pub settings_keys: [Option<&'call SecretString>; 2],
    pub explicit_region: bool,
}

impl<'call> CallValues<'call> {
    // a call with no settings tier and no region of its own: every transcription, and Polly before its region test
    #[must_use]
    pub const fn new(api_key: Option<&'call SecretString>, api_base: Option<&'call str>) -> Self {
        Self {
            api_key,
            api_base,
            settings_keys: [None, None],
            explicit_region: false,
        }
    }
}

// get_secret at the call for each name this provider's chain reaches, in LiteLLM's order, under its own name
pub async fn provider_answers(
    provider: AudioProvider,
    call: &CallValues<'_>,
    secrets: &LiveSecrets,
) -> Result<BTreeMap<String, String>, SecretLookupError> {
    // the speech and Soniox chains use `api_base or`, the ElevenLabs and Deepgram transcriptions `if api_base is None`
    let blank_base = call.api_base.is_none_or(str::is_empty);
    let no_base = call.api_base.is_none();
    let (key_name, base_name, reads_base) = match provider {
        AudioProvider::ElevenLabsSpeech => (ELEVENLABS_KEY, ELEVENLABS_BASE, blank_base),
        AudioProvider::ElevenLabsTranscription => (ELEVENLABS_KEY, ELEVENLABS_BASE, no_base),
        AudioProvider::Deepgram => (DEEPGRAM_KEY, DEEPGRAM_BASE, no_base),
        AudioProvider::Soniox => (SONIOX_KEY, SONIOX_BASE, blank_base),
        AudioProvider::AwsPolly => return region_answers(call, secrets).await,
    };
    let keyed = iter::once(call.api_key)
        .chain(call.settings_keys)
        .flatten()
        .any(|key| !key.expose_secret().is_empty());
    let mut answers = BTreeMap::new();
    if !keyed {
        text_answer(secrets, key_name, &mut answers).await?;
    }
    if reads_base {
        text_answer(secrets, base_name, &mut answers).await?;
    }
    Ok(answers)
}

// get_secret_str: an empty text or a boolean answer leaves the name out
async fn text_answer(
    secrets: &LiveSecrets,
    name: &str,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), SecretLookupError> {
    if let Some(secret) = secrets.secret_str(name).await? {
        answers.insert(name.to_owned(), secret.expose_secret().to_owned());
    }
    Ok(())
}

// both names are read before the region is chosen, each kept only when get_secret answers a str, an empty one included
async fn region_answers(
    call: &CallValues<'_>,
    secrets: &LiveSecrets,
) -> Result<BTreeMap<String, String>, SecretLookupError> {
    let mut answers = BTreeMap::new();
    if call.explicit_region {
        return Ok(answers);
    }
    for name in [REGION_NAME_VARIABLE, REGION_VARIABLE] {
        if let Some(text) = secrets.secret_if_text(name).await? {
            answers.insert(name.to_owned(), text);
        }
    }
    Ok(answers)
}
