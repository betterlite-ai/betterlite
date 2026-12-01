use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_error::proxy_exception::ProxyException;

use super::harness::Harness;
use super::support::*;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::listing::hidden_by_listing_callbacks;

#[tokio::test]
async fn hidden_by_listing_chains_the_filters_and_hides_what_they_drop() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut first = fake("FirstFilter", None, &log);
    first.overrides = overrides(Surface::Listing);
    first.listed = ListedAnswer::Names(names(&["a", "b"]));
    let mut second = fake("SecondFilter", None, &log);
    second.overrides = overrides(Surface::Listing);
    second.listed = ListedAnswer::Names(names(&["a"]));
    let fakes = [Arc::new(first), Arc::new(second)];
    let capabilities = capabilities(&callbacks(&fakes));
    let hidden = hidden_by_listing_callbacks(&auth(), &names(&["a", "b", "c"]), &capabilities)
        .await
        .unwrap();
    let expected: BTreeSet<String> = names(&["b", "c"]).into_iter().collect();
    assert_eq!(hidden, expected);
    assert_eq!(fakes[0].listed_seen(), vec![names(&["a", "b", "c"])]);
    assert_eq!(fakes[1].listed_seen(), vec![names(&["a", "b"])]);
}

#[tokio::test]
async fn hidden_by_listing_stops_when_every_name_is_gone() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut first = fake("FirstFilter", None, &log);
    first.overrides = overrides(Surface::Listing);
    first.listed = ListedAnswer::Names(Vec::new());
    let mut second = fake("SecondFilter", None, &log);
    second.overrides = overrides(Surface::Listing);
    second.listed = ListedAnswer::Names(names(&["a"]));
    let fakes = [Arc::new(first), Arc::new(second)];
    let capabilities = capabilities(&callbacks(&fakes));
    let hidden = hidden_by_listing_callbacks(&auth(), &names(&["a", "b"]), &capabilities)
        .await
        .unwrap();
    let expected: BTreeSet<String> = names(&["a", "b"]).into_iter().collect();
    assert_eq!(hidden, expected);
    assert!(fakes[1].listed_seen().is_empty());
}

#[tokio::test]
async fn hidden_by_listing_raises_the_500_proxy_exception_for_a_malformed_return() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut filter = fake("ListFilter", None, &log);
    filter.overrides = overrides(Surface::Listing);
    filter.listed = ListedAnswer::Fail(ProxyHookError::Other("bad".to_owned()));
    let fakes = [Arc::new(filter)];
    let capabilities = capabilities(&callbacks(&fakes));
    let outcome = hidden_by_listing_callbacks(&auth(), &names(&["a"]), &capabilities).await;
    assert_eq!(
        outcome,
        Err(ProxyHookError::Proxy(Box::new(ProxyException {
            message: "ListFilter.async_filter_listed_models must return a sequence of model names"
                .to_owned(),
            error_type: "internal_server_error".to_owned(),
            param: None,
            code: "500".to_owned(),
            openai_code: Some("500".to_owned()),
            headers: BTreeMap::new(),
            provider_specific_fields: BTreeMap::new(),
        })))
    );
}

#[tokio::test]
async fn hidden_by_listing_hides_nothing_without_filters() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut plain = fake("Plain", None, &log);
    plain.listed = ListedAnswer::Names(Vec::new());
    let fakes = [Arc::new(plain)];
    let capabilities = capabilities(&callbacks(&fakes));
    let outcome = hidden_by_listing_callbacks(&auth(), &names(&["a"]), &capabilities).await;
    assert_eq!(outcome, Ok(BTreeSet::new()));
    assert!(fakes[0].listed_seen().is_empty());
}
