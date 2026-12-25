use betterlite_config::sections::resource_sdk_settings::Settings as ConfiguredSettings;
use betterlite_http::client_kind::ClientKind;

use super::{Presence, Recorder, Request, Seen, upload_input, write_with};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const HOSTED: [&str; 2] = ["AZURE_API_KEY", "OPENAI_API_KEY"];

fn uploaded_key(recorder: &Recorder) -> Option<String> {
    let Some(Seen::AzureUpload(call, _)) = recorder.seen().pop() else {
        panic!("azure takes its branch");
    };
    call.api_key
}

#[test]
fn live_azure_key_comes_from_the_manager_on_every_call() {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &fake,
        &HOSTED,
        &[("AZURE_API_BASE", "https://azure.example")],
    );
    let configured = ConfiguredSettings::default();
    let recorder = Recorder::default();
    let first = Request::Upload(upload_input(Presence::Value("azure")));
    write_with(&recorder, &configured, &secrets, ClientKind::Sync, first);
    assert_eq!(uploaded_key(&recorder).as_deref(), Some("vault-key"));
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    let second = Request::Upload(upload_input(Presence::Value("azure")));
    write_with(&recorder, &configured, &secrets, ClientKind::Sync, second);
    assert_eq!(uploaded_key(&recorder).as_deref(), Some("rotated-key"));
}

#[test]
fn live_openai_target_asks_the_manager_for_nothing() {
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let recorder = Recorder::default();
    let request = Request::Upload(upload_input(Presence::Value("openai")));
    let configured = ConfiguredSettings::default();
    write_with(&recorder, &configured, &secrets, ClientKind::Sync, request);
    assert!(matches!(
        recorder.seen().pop(),
        Some(Seen::OpenAiUpload(..))
    ));
    assert!(reads(&fake).is_empty());
}
