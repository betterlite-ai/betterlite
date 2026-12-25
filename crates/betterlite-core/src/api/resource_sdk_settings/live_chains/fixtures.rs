#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

fn entries(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// the SDK's own read with no manager: the live map only
pub(crate) fn environment_only(pairs: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(entries(pairs))),
    }
}

// the SDK's own read with no manager over a whole environment map, as a service fixture holds one
pub(crate) fn live_environment(environment: BTreeMap<String, String>) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

pub(crate) fn recording(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = RecordingReader::default();
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(entries(answers));
    Arc::new(reader)
}

// a read_only manager asked only for the hosted names, over a live map holding the rest
pub(crate) fn managed(
    reader: &Arc<RecordingReader>,
    hosted: &[&str],
    pairs: &[(&str, &str)],
) -> LiveSecrets {
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    live_with_reader(
        Arc::clone(reader),
        Some(hosted_keys),
        Arc::new(AsyncMutex::new(entries(pairs))),
    )
}

pub(crate) fn reads(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(crate) fn answer(reader: &RecordingReader, name: &str, value: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), value.to_owned());
}
