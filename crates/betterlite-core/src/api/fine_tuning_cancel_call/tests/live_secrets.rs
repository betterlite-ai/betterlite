#![cfg(test)]

use rstest::rstest;

use super::{
    Recorded, base_params, base_settings, call, first_call_with, recorded_calls, scripted,
};
use crate::api::fine_tuning_cancel_call::FineTuningCancel;
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    managed, reads, recording, unhosted,
};

#[tokio::test]
async fn live_an_azure_cancel_carries_the_manager_key() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(&reader, &["AZURE_API_KEY"], &[]);
    let entry = first_call_with(base_settings(), secrets, call(Some("azure"), base_params())).await;
    let Recorded::Azure { api_key, .. } = &entry else {
        panic!("azure takes its branch");
    };
    assert_eq!(api_key.as_deref(), Some("vault-key"));
    assert_eq!(reads(&reader), vec!["AZURE_API_KEY".to_owned()]);
}

#[tokio::test]
async fn live_unset_azure_names_are_asked_in_litellm_order() {
    let reader = recording(&[]);
    let secrets = unhosted(&reader, &[]);
    let entry = first_call_with(base_settings(), secrets, call(Some("azure"), base_params())).await;
    assert!(matches!(entry, Recorded::Azure { api_key: None, .. }));
    let asked = [
        "AZURE_API_BASE",
        "AZURE_API_VERSION",
        "AZURE_OPENAI_API_KEY",
        "AZURE_API_KEY",
    ];
    assert_eq!(reads(&reader), asked.map(str::to_owned));
}

#[rstest]
#[case::openai(Some("openai"), 1)]
#[case::unsupported(Some("vertex_ai"), 0)]
#[case::null_provider(None, 0)]
#[tokio::test]
async fn live_openai_and_unsupported_cancels_ask_for_nothing(
    #[case] provider: Option<&str>,
    #[case] dispatched: usize,
) {
    let reader = recording(&[]);
    let (dispatch, calls) = scripted();
    let service = FineTuningCancel {
        dispatch,
        settings: base_settings(),
        secrets: unhosted(&reader, &[]),
    };
    let _outcome = service.run(&call(provider, base_params())).await;
    assert_eq!(recorded_calls(&calls).len(), dispatched);
    assert!(reads(&reader).is_empty());
}
