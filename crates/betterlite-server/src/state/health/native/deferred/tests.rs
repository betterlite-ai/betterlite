#![cfg(test)]

use betterlite_server_management::health_probe_modes::calls::ProbeCall;
use betterlite_server_ops::health_native_backend::seams::{
    EmbeddingProbeCall as _, TextCompletionProbeCall as _,
};
use rstest::rstest;

use super::UnavailableProbe;

#[rstest]
#[case::embedding("embedding")]
#[case::completion("completion")]
#[tokio::test]
async fn unavailable_probe_names_the_deferred_mode(#[case] mode: &str) {
    let call = ProbeCall {
        parameters: indexmap::IndexMap::new(),
        api_key: None,
        logging: None,
    };
    let result = if mode == "embedding" {
        UnavailableProbe.embed(call).await
    } else {
        UnavailableProbe.complete(call).await
    };
    assert!(result.unwrap_err().to_string().contains(mode));
}
