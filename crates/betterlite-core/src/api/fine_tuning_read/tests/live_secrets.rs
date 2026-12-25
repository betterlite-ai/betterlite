#![cfg(test)]

use betterlite_config::sections::resource_sdk_settings::Settings as ConfiguredSettings;
use rstest::rstest;

use super::{Fake, azure, azure_job, input, page, run_with};
use crate::api::fine_tuning_read::service::FineTuningRead;
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    answer, managed, reads, recording, unhosted,
};

#[rstest]
#[case::list(r#"{"list": {"provider": "azure"}}"#, page)]
#[case::retrieve(
    r#"{"retrieve": {"fine_tuning_job_id": "ft_a", "provider": "azure"}}"#,
    azure_job
)]
#[tokio::test]
async fn live_an_azure_read_carries_the_manager_key(
    #[case] source: &str,
    #[case] reply: fn() -> Vec<u8>,
) {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(&reader, &["AZURE_API_KEY"], &[]);
    let fake = Fake::answering(&reply());
    run_with(
        &fake,
        &ConfiguredSettings::default(),
        secrets,
        &input(source),
    )
    .await
    .expect("the provider answered");
    assert_eq!(azure(&fake.calls()).api_key.as_deref(), Some("vault-key"));
    assert_eq!(reads(&reader), vec!["AZURE_API_KEY".to_owned()]);
}

#[tokio::test]
async fn live_a_changed_answer_reaches_the_next_read() {
    let reader = recording(&[("AZURE_API_KEY", "first-key")]);
    let fake = Fake::answering(&page());
    let service = FineTuningRead {
        dispatch: fake.clone(),
        settings: ConfiguredSettings::default(),
        secrets: managed(&reader, &["AZURE_API_KEY"], &[]),
    };
    let list = input(r#"{"list": {"provider": "azure"}}"#);
    service.run(&list).await.expect("the provider answered");
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    service.run(&list).await.expect("the provider answered");
    let keys: Vec<Option<String>> = fake
        .calls()
        .into_iter()
        .map(|call| azure(&[call]).api_key)
        .collect();
    assert_eq!(
        keys,
        [Some("first-key".to_owned()), Some("rotated-key".to_owned())]
    );
}

#[rstest]
#[case::openai(r#"{"list": {}}"#, 1)]
#[case::unsupported(r#"{"list": {"provider": "anthropic"}}"#, 0)]
#[case::unsupported_retrieve(
    r#"{"retrieve": {"fine_tuning_job_id": "ft_a", "provider": "anthropic"}}"#,
    0
)]
#[tokio::test]
async fn live_openai_and_unsupported_reads_ask_for_nothing(
    #[case] source: &str,
    #[case] dispatched: usize,
) {
    let reader = recording(&[]);
    let fake = Fake::answering(&page());
    let secrets = unhosted(&reader, &[]);
    let _outcome = run_with(
        &fake,
        &ConfiguredSettings::default(),
        secrets,
        &input(source),
    )
    .await;
    assert_eq!(fake.calls().len(), dispatched);
    assert!(reads(&reader).is_empty());
}
