use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use tokio::sync::Mutex as AsyncMutex;

pub(super) fn object(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON fixture")
}

pub(super) fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn live_environment(pairs: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment(pairs))),
    }
}

pub(super) fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(environment(pairs));
    Arc::new(recording)
}
