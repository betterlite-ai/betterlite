#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};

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

// a manager with no hosted_keys list, which get_secret asks for every name
pub(crate) fn every_name(reader: &Arc<RecordingReader>) -> LiveSecrets {
    live_with_reader(
        Arc::clone(reader),
        None,
        Arc::new(AsyncMutex::new(BTreeMap::new())),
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

// the call's key and credentials and the settings' own tiers a test sets; every other field stays unset
pub(crate) fn tiers(
    call_key: Option<&str>,
    call_credentials: Option<&str>,
    api_key: Option<&str>,
    azure_key: Option<&str>,
    vertex_location: Option<&str>,
) -> (ResourceSdkSettings, ResourceSdkRequestOptions) {
    let settings = ResourceSdkSettings {
        api_base: None,
        api_version: None,
        api_key: api_key.map(SecretString::from),
        openai_key: None,
        azure_key: azure_key.map(SecretString::from),
        azure_ad_token: None,
        organization: None,
        vertex_project: None,
        vertex_location: vertex_location.map(str::to_owned),
        openai_base_url: None,
        openai_api_base: None,
        openai_api_key: None,
        openai_organization: None,
        azure_api_base: None,
        azure_api_version: None,
        azure_openai_api_key: None,
        azure_api_key: None,
        vertexai_project: None,
        vertexai_location: None,
        vertexai_credentials: None,
    };
    let request = ResourceSdkRequestOptions {
        api_base: None,
        api_version: None,
        api_key: call_key.map(SecretString::from),
        organization: None,
        vertex_project: None,
        vertex_location: None,
        vertex_credentials: call_credentials.map(SecretString::from),
    };
    (settings, request)
}
