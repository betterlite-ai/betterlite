#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::panic::catch_unwind;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_context::agentic_callback::{AgenticCallback, AgenticOverrides};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    PreRequestHook, SearchRequest, SearchShortCircuit,
};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::error::RegistryError;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::hooks::DeploymentHook;
use indexmap::IndexMap;
use rstest::rstest;

use super::Slot;
use super::error::SdkCallbackError;
use super::list::{SdkCallbackEntry, SdkCallbackList};
use crate::app::callbacks::start;
use crate::app::tests::started_state;
use crate::proxy_logging::state::callbacks::get_proxy_hook;
use crate::routes::tests::{empty_config, state_for};
use crate::server::ServerError;
use crate::state::logging_wiring;

struct Hook(&'static str);

impl CallbackLogger for Hook {
    fn callback_name(&self) -> &str {
        self.0
    }
}

impl DeploymentHook for Hook {}

impl AgenticCallback for Hook {
    fn callback_name(&self) -> &str {
        self.0
    }

    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides::default()
    }
}

#[async_trait]
impl PreRequestHook for Hook {
    fn callback_name(&self) -> &str {
        self.0
    }

    async fn pre_request(
        &self,
        _model: &str,
        _messages: &[Json],
        _kwargs: &mut IndexMap<String, Json>,
    ) -> Result<Option<IndexMap<String, Json>>, MessagesExecuteError> {
        Ok(None)
    }
}

#[async_trait]
impl SearchShortCircuit for Hook {
    fn callback_name(&self) -> &str {
        self.0
    }

    async fn try_short_circuit_search(
        &self,
        _request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, MessagesExecuteError> {
        Ok(None)
    }
}

pub(crate) fn entry(name: &'static str) -> SdkCallbackEntry {
    let hook = Arc::new(Hook(name));
    SdkCallbackEntry {
        name: name.to_owned(),
        deployment: Some(Arc::<Hook>::clone(&hook)),
        agentic: Some(Arc::<Hook>::clone(&hook)),
        pre_request: Some(Arc::<Hook>::clone(&hook)),
        search: Some(hook),
    }
}

fn assert_views<View>(actual: &[Arc<View>], expected: [&Arc<View>; 3])
where
    View: ?Sized,
{
    assert_eq!(actual.len(), expected.len());
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(found, wanted)| Arc::ptr_eq(found, wanted))
    );
}

#[test]
fn list_views_skip_absent_hooks() {
    let mut first = entry("first");
    first.pre_request = None;
    let mut second = entry("both");
    second.search = None;
    let mut third = entry("both");
    third.deployment = None;
    let mut fourth = entry("last");
    fourth.agentic = None;
    let list = SdkCallbackList {
        entries: vec![first, second, third, fourth],
    };
    assert_eq!(list.names(), ["first", "both", "both", "last"]);
    let views = &list.entries;
    assert_views(
        &list.deployment_hooks(),
        [0_usize, 1, 3].map(|index| views[index].deployment.as_ref().unwrap()),
    );
    assert_views(
        &list.agentic_callbacks(),
        [0_usize, 1, 2].map(|index| views[index].agentic.as_ref().unwrap()),
    );
    assert_views(
        &list.pre_request_hooks(),
        [1_usize, 2, 3].map(|index| views[index].pre_request.as_ref().unwrap()),
    );
    assert_views(
        &list.search_short_circuits(),
        [0_usize, 2, 3].map(|index| views[index].search.as_ref().unwrap()),
    );
}

#[test]
fn slot_replace_moves_to_end() {
    let slot = Slot {
        current: Arc::new(RwLock::new(Arc::new(SdkCallbackList {
            entries: vec![entry("web"), entry("one"), entry("web"), entry("two")],
        }))),
    };
    let before = slot.snapshot().unwrap();
    let replacement = entry("web");
    let search = Arc::clone(replacement.search.as_ref().unwrap());
    slot.replace("web", Some(replacement)).unwrap();
    let after = slot.snapshot().unwrap();
    assert_eq!(before.names(), ["web", "one", "web", "two"]);
    assert_eq!(after.names(), ["one", "two", "web"]);
    assert!(Arc::ptr_eq(&after.search_short_circuits()[2], &search));
    assert!(slot.contains("web").unwrap());
    assert!(!slot.contains("missing").unwrap());
    slot.replace("web", None).unwrap();
    assert_eq!(slot.snapshot().unwrap().names(), ["one", "two"]);
    assert!(!slot.contains("web").unwrap());
    assert!(slot.contains("one").unwrap());
}

#[test]
fn slot_disable_removes_all() {
    let slot = Slot {
        current: Arc::new(RwLock::new(Arc::new(SdkCallbackList {
            entries: vec![entry("web"), entry("other"), entry("web")],
        }))),
    };
    slot.replace("web", None).unwrap();
    assert_eq!(slot.snapshot().unwrap().names(), ["other"]);
    slot.replace("web", Some(entry("web"))).unwrap();
    assert_eq!(slot.snapshot().unwrap().names(), ["other", "web"]);
}

#[tokio::test]
async fn slot_poison_is_an_error() {
    let state = started_state(&empty_config()).await;
    let slot = &state.sdk_callbacks;
    catch_unwind(|| {
        let _guard = slot.current.write().unwrap();
        panic!("writer failed");
    })
    .unwrap_err();
    assert!(matches!(slot.snapshot(), Err(SdkCallbackError::Poisoned)));
    assert!(matches!(
        slot.contains("web"),
        Err(SdkCallbackError::Poisoned)
    ));
    assert!(matches!(
        slot.replace("web", None),
        Err(SdkCallbackError::Poisoned)
    ));
    assert!(matches!(
        slot.install(&state.config, &state.shared),
        Err(ServerError::SdkCallbacks {
            source: SdkCallbackError::Poisoned,
        })
    ));
    let error = start(&state).await.unwrap_err();
    assert!(matches!(
        error.source().unwrap().downcast_ref::<SdkCallbackError>(),
        Some(SdkCallbackError::Poisoned)
    ));
    assert_eq!(
        error.to_string(),
        "could not install SDK callbacks: the SDK callback list lock is poisoned"
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn install_skips_other_callbacks() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  callbacks: [prometheus, dynamic_rate_limiter]\n  success_callback: [compression_interception]\n")
    .unwrap();
    let state = state_for(&config);
    let slot = &state.sdk_callbacks;
    assert!(slot.snapshot().unwrap().names().is_empty());
    slot.replace("web", Some(entry("web"))).unwrap();
    slot.install(&config, &state.shared).unwrap();
    assert!(slot.snapshot().unwrap().names().is_empty());
}

#[rstest]
#[case::compression(
    "compression_interception",
    "code_interpreter_interception",
    "compression_interception"
)]
#[case::websearch(
    "websearch_interception",
    "compression_interception",
    "websearch_interception"
)]
#[case::interpreter(
    "code_interpreter_interception",
    "websearch_interception",
    "websearch_interception"
)]
#[tokio::test]
async fn install_fails_atomically(
    #[case] first: &str,
    #[case] second: &str,
    #[case] failing: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  callbacks: [prometheus, {first}, {second}]\n"
    ))
    .unwrap();
    let state = state_for(&config);
    let slot = &state.sdk_callbacks;
    slot.replace("old", Some(entry("old"))).unwrap();
    let before = slot.snapshot().unwrap();
    let error = slot.install(&config, &state.shared).unwrap_err();
    assert!(matches!(
        error,
        ServerError::CallbackLoggers(RegistryError::UnavailableAdapter { name }) if name == failing
    ));
    assert!(Arc::ptr_eq(&before, &slot.snapshot().unwrap()));
}

#[tokio::test]
async fn install_after_proxy_hooks() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  callbacks: [compression_interception, websearch_interception, code_interpreter_interception]\n")
    .unwrap();
    let state = started_state(&config).await;
    let error = start(&state).await.unwrap_err();
    assert!(get_proxy_hook(&state.shared.proxy_logging, "parallel_request_limiter").is_some());
    assert!(matches!(
        error,
        ServerError::CallbackLoggers(RegistryError::UnavailableAdapter { name })
            if name == "compression_interception"
    ));
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}
