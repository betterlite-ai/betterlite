#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;

use super::NoRouter;
use super::RouterSource as _;
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

fn empty_router() -> Arc<ProxyRouter> {
    Arc::new(
        ProxyRouter::build(RouterParts {
            entries: Vec::new(),
            generated_ids: Vec::new(),
            settings: RouterSettings::default(),
            model_group_alias: IndexMap::new(),
            routing_groups: None,
            search_tools: Vec::new(),
            cache_responses: false,
            environment: BTreeMap::new(),
            construction: RouterConstruction::default(),
            timezones: TimeZoneDatabase::from_env(),
        })
        .expect("an empty router builds"),
    )
}

#[test]
fn an_owned_router_is_always_current() {
    let router = empty_router();
    let first = router.current().expect("an owned router is current");
    let second = router.current().expect("an owned router is current");
    assert!(Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&first, &router));
}

#[test]
fn no_router_carries_the_litellm_no_llm_router_text() {
    assert_eq!(NoRouter.to_string(), "No models configured on proxy");
}
