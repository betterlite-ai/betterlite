use rust_decimal::Decimal;

use super::{
    EXPLICIT_KEY, EXPLICIT_URL, HF, INFERRED_KEY, assert_max_tokens, assert_no_helper_entry,
    assert_soft, billing_args, chat_usage, dec, hf_response, hf_service, logged_charge,
    soft_charge,
};

#[tokio::test]
async fn full_record_eviction_rebuilds_each_charge() {
    let (service, log) = hf_service(1);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let hf_call = billing_args(Some(&response), "org/model", HF, None);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &hf_call).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL, EXPLICIT_URL]);
    let openai_response = hf_response(&usage, None, "gpt-4o");
    let openai_args = billing_args(Some(&openai_response), "gpt-4o", Some("openai"), None);
    assert_eq!(soft_charge(&service, &openai_args).await, dec("0.02"));
    assert_eq!(log.calls(), 2);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    let mut custom = billing_args(Some(&response), "org/model", HF, None);
    custom.charge.custom_cost_per_second = Some(dec("2"));
    custom.charge.total_time = Some(dec("2000"));
    let custom_expected = (dec("4"), Some(dec("4")));
    assert_eq!(logged_charge(&service, &custom).await, custom_expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL; 3]);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(logged_charge(&service, &custom).await, custom_expected);
    assert_eq!(log.calls(), 3);
}
#[tokio::test]
async fn eviction_leaves_a_soft_record_until_the_next_charge() {
    let (service, log) = hf_service(1);
    let args = billing_args(None, INFERRED_KEY, HF, None);
    soft_charge(&service, &args).await;
    assert_max_tokens(&service, EXPLICIT_KEY);
    let lookup = &service.lookup;
    let provider = Some("openai");
    lookup.prefetch_model_info("gpt-4o", provider, None).await;
    assert_soft(&service);
    soft_charge(&service, &args).await;
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL; 2]);
    let (disabled, disabled_log) = hf_service(0);
    assert_eq!(soft_charge(&disabled, &args).await, Decimal::ZERO);
    assert_soft(&disabled);
    assert_eq!(disabled_log.calls(), 1);
}
