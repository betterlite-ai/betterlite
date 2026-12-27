#![cfg(test)]

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::sync::Mutex as AsyncMutex;

use super::{Fixture, environment_of, fixture};
use crate::messages_host_binding::live::{HostStep, SourceRequest, read_sources};
use crate::messages_host_binding::select_messages_host;

pub(super) async fn live_fixture(
    provider: &str,
    pairs: &[(&str, &str)],
    step: HostStep<'_>,
) -> Fixture {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment_of(pairs))),
    };
    let config = select_messages_host(provider).unwrap();
    let input = SourceRequest {
        api_key: None,
        api_base: None,
        step,
        global_api_key: None,
        use_bearer_for_custom_base: false,
    };
    let sources = read_sources(&secrets, &config, input).await.unwrap();
    let mut result = fixture(sources.lookup);
    result.host = sources.host;
    result.eden = sources.eden;
    result.anthropic = sources.anthropic;
    result
}
