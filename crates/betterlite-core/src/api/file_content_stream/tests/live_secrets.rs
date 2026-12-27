use super::*;
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const HOSTED: [&str; 2] = ["AZURE_API_KEY", "OPENAI_API_KEY"];

fn azure_key(read: &FileContentStream<'_, FakeDispatch>) -> Option<String> {
    let Some(Sent {
        target: Seen::Azure { api_key, .. },
        ..
    }) = sent(read).pop()
    else {
        panic!("azure takes its branch");
    };
    api_key
}

#[tokio::test]
async fn live_azure_key_comes_from_the_manager_on_every_call() {
    let env = Env::default();
    let resolution = env.resolution();
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &fake,
        &HOSTED,
        &[("AZURE_API_BASE", "https://azure.example")],
    );
    let read = service_with(&resolution, default_settings(), &[], secrets);
    let kwargs = ContentKwargs::default();
    let mut call = content_call(&kwargs);
    call.custom_llm_provider = Some(String::from("azure"));
    run(&read, ContentEntry::Sync, &call, bare()).await.unwrap();
    assert_eq!(azure_key(&read).as_deref(), Some("vault-key"));
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    run(&read, ContentEntry::Sync, &call, bare()).await.unwrap();
    assert_eq!(azure_key(&read).as_deref(), Some("rotated-key"));
}

#[tokio::test]
async fn live_openai_target_asks_the_manager_for_nothing() {
    let env = Env::default();
    let resolution = env.resolution();
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let read = service_with(&resolution, default_settings(), &[], secrets);
    let kwargs = ContentKwargs::default();
    let mut call = content_call(&kwargs);
    call.custom_llm_provider = Some(String::from("openai"));
    run(&read, ContentEntry::Sync, &call, bare()).await.unwrap();
    assert!(matches!(
        sent(&read).pop().unwrap().target,
        Seen::Compatible { .. }
    ));
    assert!(reads(&fake).is_empty());
}
