use super::{FileListing, Seen, bare_settings, kwargs, retrieved, service_with};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const HOSTED: [&str; 2] = ["AZURE_API_KEY", "OPENAI_API_KEY"];

#[tokio::test]
async fn live_azure_key_comes_from_the_manager_on_every_call() {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &fake,
        &HOSTED,
        &[("AZURE_API_BASE", "https://azure.example")],
    );
    let read = service_with(bare_settings(), FileListing::Files(Vec::new()), secrets);
    let Seen::Azure { api_key, .. } = retrieved(&read, &kwargs("azure")).await else {
        panic!("azure takes its branch");
    };
    assert_eq!(api_key.as_deref(), Some("vault-key"));
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    let Seen::Azure {
        api_key: rotated, ..
    } = retrieved(&read, &kwargs("azure")).await
    else {
        panic!("azure takes its branch");
    };
    assert_eq!(rotated.as_deref(), Some("rotated-key"));
}

#[tokio::test]
async fn live_openai_target_asks_the_manager_for_nothing() {
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let read = service_with(bare_settings(), FileListing::Files(Vec::new()), secrets);
    let seen = retrieved(&read, &kwargs("openai")).await;
    assert!(matches!(seen, Seen::Compatible { .. }));
    assert!(reads(&fake).is_empty());
}
