use std::collections::BTreeMap;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::{Raw, Settings};
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use indexmap::IndexMap;

use super::super::setup::startup::{Lists, Startup, startup_lists, webhook_identities};
use crate::deployment_sync::callbacks::{CallbackEntry, CallbackList};

const LIMITER: &str = "_PROXY_VirtualKeyModelMaxBudgetLimiter";
const COST: &str = "_ProxyDBLogger";
const SHADOW: &str = "ShadowEvalLogger";
const ROUTED: &str = "deployment_callback_on_success";
const COOLED: &str = "deployment_callback_on_failure";

fn settings(limit: usize, callbacks: &[&str], success: &[&str], failure: &[&str]) -> Settings {
    let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let mut parsed = Settings::default();
    parsed.max_callbacks = limit;
    parsed.callbacks = owned(callbacks);
    parsed.success_callback = owned(success);
    parsed.failure_callback = owned(failure);
    parsed
}

fn replay(settings: &Settings, starts: &dyn Fn(&str) -> bool, extra: &[CallbackEntry]) -> Lists {
    startup_lists(&Startup {
        settings,
        webhooks: &webhook_identities(settings, &BTreeMap::new()),
        starts,
        extra,
    })
    .lists
}

// Each entry of `list` as its class, with a trailing quote marking a string
fn listed(lists: &Lists, list: CallbackList) -> Vec<String> {
    lists
        .iter()
        .filter(|(at, _)| *at == list)
        .map(|(_, item)| {
            let class = item.class();
            if matches!(item, CallbackEntry::Name(_)) {
                format!("{class}'")
            } else {
                class.to_owned()
            }
        })
        .collect()
}

fn none(_: &str) -> bool {
    false
}

fn all(_: &str) -> bool {
    true
}

// proxy_server.py:2616-2617,2751-2759 and router.py:1165-1181 fill each list before utils.py:1412-1417 fans the general loggers out
#[test]
fn startup_fills_lists_in_order() {
    let lists = replay(&settings(100, &[], &[], &[]), &none, &[]);
    assert_eq!(
        listed(&lists, CallbackList::Callbacks),
        [LIMITER, COST, SHADOW]
    );
    let success = [ROUTED, LIMITER, COST, SHADOW];
    assert_eq!(listed(&lists, CallbackList::SuccessCallback), success);
    let asynchronous = [ROUTED, COST, LIMITER, SHADOW];
    assert_eq!(
        listed(&lists, CallbackList::AsyncSuccessCallback),
        asynchronous
    );
    let failure = [COOLED, LIMITER, COST, SHADOW];
    assert_eq!(listed(&lists, CallbackList::FailureCallback), failure);
    assert_eq!(listed(&lists, CallbackList::AsyncFailureCallback), failure);
}

// logging_callback_manager.py:151-163 checks each list's own length before an add
#[test]
fn limit_caps_each_list() {
    let lists = replay(&settings(2, &[], &[], &[]), &none, &[]);
    assert_eq!(listed(&lists, CallbackList::Callbacks), [LIMITER, COST]);
    assert_eq!(
        listed(&lists, CallbackList::SuccessCallback),
        [ROUTED, LIMITER]
    );
    assert_eq!(
        listed(&lists, CallbackList::AsyncSuccessCallback),
        [ROUTED, COST]
    );
    assert_eq!(
        listed(&lists, CallbackList::FailureCallback),
        [COOLED, LIMITER]
    );
    assert!(replay(&settings(0, &[], &[], &[]), &none, &[]).is_empty());
}

// callback_utils.py:397-400 extends litellm.callbacks without the limit, and utils.py:1388-1401 replaces only the strings that build
#[test]
fn yaml_callbacks_extend_past_limit() {
    let yaml = settings(1, &["focus", "my_handler"], &[], &[]);
    let built = replay(&yaml, &all, &[]);
    let general = [LIMITER, "focus", "my_handler"];
    assert_eq!(listed(&built, CallbackList::Callbacks), general);
    let failed = replay(&yaml, &none, &[]);
    let kept = [LIMITER, "focus'", "my_handler"];
    assert_eq!(listed(&failed, CallbackList::Callbacks), kept);
    let roomy = settings(100, &["focus"], &[], &[]);
    let unbuilt = replay(&roomy, &none, &[]);
    let success = listed(&unbuilt, CallbackList::SuccessCallback);
    assert!(!success.iter().any(|class| class.starts_with("focus")));
    let fanned = replay(&roomy, &all, &[]);
    assert!(listed(&fanned, CallbackList::FailureCallback).contains(&"focus".to_owned()));
}

// logging_callback_manager.py:68-82 routes dynamodb and openmeter to the asynchronous list and skips a string a list holds
#[test]
fn event_names_route_and_dedupe() {
    let success = ["athina", "athina", "dynamodb", "openmeter", "athina"];
    let lists = replay(&settings(100, &[], &success, &["athina"]), &none, &[]);
    let synchronous = listed(&lists, CallbackList::SuccessCallback);
    assert_eq!(synchronous[..2], ["athina'".to_owned(), ROUTED.to_owned()]);
    let asynchronous = listed(&lists, CallbackList::AsyncSuccessCallback);
    assert_eq!(
        asynchronous[..2],
        ["dynamodb'".to_owned(), "openmeter'".to_owned()]
    );
    let failure = listed(&lists, CallbackList::FailureCallback);
    assert_eq!(failure[..2], ["athina'".to_owned(), COOLED.to_owned()]);
    // Only the synchronous strings build, so an openmeter string stays in the asynchronous list.
    let routed = replay(&settings(100, &[], &["openmeter"], &[]), &all, &[]);
    let stored = listed(&routed, CallbackList::AsyncSuccessCallback);
    assert_eq!(stored.first().map(String::as_str), Some("openmeter'"));
    let mut names = vec!["athina"; 99];
    names.push("vantage");
    let crowded = replay(&settings(100, &[], &names, &[]), &all, &[]);
    let built = listed(&crowded, CallbackList::SuccessCallback);
    assert_eq!(built.len(), 6);
    assert_eq!(built.last().map(String::as_str), Some("vantage"));
}

fn webhook_settings(headers: &str) -> Settings {
    let source = format!(
        "callback_settings:\n  vantage:\n    callback_type: generic_api\n    endpoint: https://webhook.test\n{headers}litellm_settings:\n  success_callback: [vantage, sumologic, langfuse]\n"
    );
    let (raw, _) = Raw::parse(&source).unwrap();
    raw.convert(&BTreeMap::new()).unwrap()
}

// logging_callback_manager.py:165-243 makes a GenericAPILogger of a full webhook entry or a compatible name, which no later build replaces
#[test]
fn webhook_and_compatible_names_are_objects() {
    let full = webhook_settings("    headers: {X-Callback: generic}\n");
    let lists = replay(&full, &all, &[]);
    let success = listed(&lists, CallbackList::SuccessCallback);
    assert_eq!(
        success[..3],
        ["GenericAPILogger", "GenericAPILogger", ROUTED]
    );
    assert!(success.contains(&"langfuse".to_owned()));
    assert!(!success.contains(&"langfuse'".to_owned()));
    let asynchronous = listed(&lists, CallbackList::AsyncSuccessCallback);
    assert!(!asynchronous.contains(&"vantage".to_owned()));
    let partial = replay(&webhook_settings(""), &all, &[]);
    let built = listed(&partial, CallbackList::AsyncSuccessCallback);
    assert!(built.contains(&"vantage".to_owned()));
}

// utils.py:601-621 tries both lists before it removes the string, even when neither has room
#[test]
fn built_names_replace_strings() {
    let full = replay(&settings(1, &[], &["vantage"], &["focus"]), &all, &[]);
    assert!(listed(&full, CallbackList::SuccessCallback).is_empty());
    assert!(listed(&full, CallbackList::FailureCallback).is_empty());
    assert_eq!(listed(&full, CallbackList::AsyncSuccessCallback), [ROUTED]);
    let roomy = replay(&settings(100, &[], &["vantage", "athina"], &[]), &all, &[]);
    let success = listed(&roomy, CallbackList::SuccessCallback);
    assert_eq!(success.last().map(String::as_str), Some("vantage"));
    assert!(success.contains(&"athina'".to_owned()));
    assert!(!success.contains(&"vantage'".to_owned()));
    let asynchronous = listed(&roomy, CallbackList::AsyncSuccessCallback);
    assert_eq!(asynchronous.last().map(String::as_str), Some("vantage"));
    let unbuilt = replay(&settings(100, &[], &["vantage"], &[]), &none, &[]);
    let kept = listed(&unbuilt, CallbackList::SuccessCallback);
    assert_eq!(kept.first().map(String::as_str), Some("vantage'"));
}

// utils.py:603-606 leaves the string when the event already lists the class
#[test]
fn existing_class_keeps_string() {
    let lists = replay(&settings(100, &["vantage"], &["vantage"], &[]), &all, &[]);
    let success = listed(&lists, CallbackList::SuccessCallback);
    assert!(success.contains(&"vantage'".to_owned()));
    assert!(success.contains(&"vantage".to_owned()));
}

fn logger(class: &str, attributes: IndexMap<String, Attribute>) -> CallbackEntry {
    CallbackEntry::Logger(CallbackIdentity {
        class_name: class.to_owned(),
        attributes,
    })
}

// Server startup's general loggers join after cost tracking while litellm.callbacks has room, and a class startup listed counts once
#[test]
fn extras_join_after_cost() {
    let hook = [logger("hook", IndexMap::new())];
    let full = replay(&settings(4, &[], &[], &[]), &none, &hook);
    let general = [LIMITER, COST, SHADOW, "hook"];
    assert_eq!(listed(&full, CallbackList::Callbacks), general);
    assert!(!listed(&full, CallbackList::SuccessCallback).contains(&"hook".to_owned()));
    let roomy = replay(&settings(5, &[], &[], &[]), &none, &hook);
    assert!(listed(&roomy, CallbackList::SuccessCallback).contains(&"hook".to_owned()));
    let tagged = IndexMap::from([("slot".to_owned(), Attribute::Integer(1_i64))]);
    let twin = [logger(LIMITER, tagged)];
    let listed_once = replay(&settings(100, &[], &[], &[]), &none, &twin);
    assert_eq!(
        listed(&listed_once, CallbackList::Callbacks),
        [LIMITER, COST, SHADOW]
    );
    let item = logger("hook", IndexMap::new());
    assert!(roomy.contains(&(CallbackList::AsyncFailureCallback, item)));
}
