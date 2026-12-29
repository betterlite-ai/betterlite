use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use betterlite_config::sections::settings::JsonValue;

pub(super) fn object(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON fixture")
}

pub(super) fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn live(pairs: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(Mutex::new(environment(pairs))),
    }
}
