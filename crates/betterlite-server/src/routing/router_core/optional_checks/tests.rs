#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::ptr;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_router::affinity_claims::identity::AffinityFlag;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::static_eligibility::optional::OptionalPreCallCheck;

use crate::routing::model_rate_limits::tests::rate_limit_inputs;
use crate::routing::prompt_affinity::tests::{
    cache_at, clock, event, inputs, loaded, payload, pinned_after,
};
use crate::routing::router_core::RouterServices;

const PROMPT_CACHING: [OptionalPreCallCheck; 1] = [OptionalPreCallCheck::PromptCaching];
const RATE_LIMITS: [OptionalPreCallCheck; 1] = [OptionalPreCallCheck::EnforceModelRateLimits];
const ENCRYPTED: [OptionalPreCallCheck; 1] = [OptionalPreCallCheck::EncryptedContentAffinity];
// a group naming the check, with and without a list for Router.__init__ to hand add_optional_pre_call_checks
const GROUPED: &str = "model_list: []\nrouter_settings:\n  model_group_affinity_config:\n    gpt-4o: [encrypted_content_affinity]\n";
const GROUPED_LISTED: &str = "model_list: []\nrouter_settings:\n  optional_pre_call_checks: [encrypted_content_affinity]\n  model_group_affinity_config:\n    gpt-4o: [encrypted_content_affinity]\n";

fn services(checks: &[&str]) -> RouterServices {
    RouterServices::from_config(&loaded(checks), inputs(cache_at(clock())))
        .expect("the router builds")
        .with_model_rate_limits(Some(rate_limit_inputs()))
}

fn sourced(source: &str) -> RouterServices {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(source)
        .expect("the test config loads");
    RouterServices::from_config(&config, inputs(cache_at(clock()))).expect("the router builds")
}

// set_optional_pre_call_checks with the running router's applied list
pub(crate) fn reconciled(services: &RouterServices, checks: &[OptionalPreCallCheck]) -> bool {
    services.optional.reconcile(Some(checks))
}

// add_optional_pre_call_checks builds PromptCachingDeploymentCheck when a later list names it, and the stage reads the one service every time
#[tokio::test]
async fn a_list_naming_prompt_caching_builds_its_check_once() {
    let services = services(&[]);
    assert!(services.prompt_affinity().is_none());
    assert!(reconciled(&services, &PROMPT_CACHING));
    let first = services
        .prompt_affinity()
        .expect("the list enables the check");
    services
        .async_log_success_event(event(payload()))
        .await
        .expect("the success event is logged");
    assert_eq!(pinned_after(&services).await.as_deref(), Some("dep-a"));
    assert!(reconciled(&services, &[]));
    assert!(reconciled(&services, &PROMPT_CACHING));
    let again = services
        .prompt_affinity()
        .expect("the list enables the check again");
    assert!(ptr::eq(first, again));
    assert_eq!(pinned_after(&services).await.as_deref(), Some("dep-a"));
}

// _remove_optional_callbacks_of_type: the dropped check is no stage and no callback, so a success while it is off pins nothing
#[tokio::test]
async fn a_list_leaving_prompt_caching_out_drops_its_check_and_logger() {
    let services = services(&["prompt_caching"]);
    assert!(services.prompt_affinity().is_some());
    assert!(reconciled(&services, &RATE_LIMITS));
    assert!(services.prompt_affinity().is_none());
    services
        .async_log_success_event(event(payload()))
        .await
        .expect("a dropped check ignores the event");
    assert!(reconciled(&services, &PROMPT_CACHING));
    assert!(pinned_after(&services).await.is_none());
}

// enforce_model_rate_limits is runtime-toggleable too: one service, answered only while the list keeps it
#[test]
fn enforce_model_rate_limits_toggles_the_same_way() {
    let services = services(&[]);
    assert!(services.model_rate_limits().is_none());
    assert!(reconciled(&services, &RATE_LIMITS));
    let first = services
        .model_rate_limits()
        .expect("the list enables the check");
    assert!(services.prompt_affinity().is_none());
    assert!(reconciled(&services, &PROMPT_CACHING));
    assert!(services.model_rate_limits().is_none());
    assert!(services.prompt_affinity().is_some());
    assert!(reconciled(&services, &RATE_LIMITS));
    let again = services
        .model_rate_limits()
        .expect("the list enables the check again");
    assert!(ptr::eq(first, again));
    assert!(services.prompt_affinity().is_none());
}

// an existing DeploymentAffinityCheck ORs each flag in, and a list without the affinity checks never turns one off
#[test]
fn session_affinity_after_deployment_affinity_keeps_both_flags() {
    let services = services(&["deployment_affinity"]);
    let both = BTreeSet::from([AffinityFlag::Deployment, AffinityFlag::Session]);
    assert!(reconciled(
        &services,
        &[OptionalPreCallCheck::SessionAffinity]
    ));
    let first = services.deployment_affinity().expect("the check stays");
    assert_eq!(first.flags_for("gpt-4o"), both);
    assert!(reconciled(&services, &PROMPT_CACHING));
    assert!(reconciled(&services, &[]));
    let kept = services
        .deployment_affinity()
        .expect("no list removes the check");
    assert!(ptr::eq(first, kept));
    assert_eq!(kept.flags_for("gpt-4o"), both);
}

// add_optional_pre_call_checks registers DeploymentAffinityCheck the first time a list names one of its flags
#[test]
fn a_first_affinity_flag_registers_the_check() {
    let services = services(&["prompt_caching"]);
    assert!(services.deployment_affinity().is_none());
    assert!(reconciled(&services, &RATE_LIMITS));
    assert!(services.deployment_affinity().is_none());
    assert!(reconciled(
        &services,
        &[OptionalPreCallCheck::ResponsesApiDeploymentCheck]
    ));
    let registered = services
        .deployment_affinity()
        .expect("the flag registers the check");
    assert_eq!(
        registered.flags_for("gpt-4o"),
        BTreeSet::from([AffinityFlag::ResponsesApi])
    );
}

// a list equal to the last one by value is not reconciled again, and a null list returns before anything changes
#[test]
fn the_same_list_twice_reconciles_once() {
    let services = services(&["prompt_caching"]);
    assert!(!services.optional.reconcile(None));
    assert!(services.prompt_affinity().is_some());
    assert!(reconciled(&services, &RATE_LIMITS));
    assert!(!reconciled(&services, &RATE_LIMITS));
    assert!(!services.optional.reconcile(None));
    assert!(services.model_rate_limits().is_some());
    assert!(services.prompt_affinity().is_none());
    assert!(reconciled(&services, &[]));
    assert!(!reconciled(&services, &[]));
    assert!(services.model_rate_limits().is_none());
}

// an unknown name in the config registers nothing, and the checks it names start enabled
#[test]
fn the_config_list_seeds_the_enabled_checks() {
    let services = services(&["enforce_model_rate_limits", "no_such_check"]);
    assert!(services.model_rate_limits().is_some());
    assert!(services.prompt_affinity().is_none());
    assert!(services.deployment_affinity().is_none());
}

// _ensure_deployment_affinity_callback: a marker-stamping complexity router registers the check with every global flag off
#[test]
fn a_marker_stamping_router_registers_the_affinity_check() {
    let marker = sourced(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config: {}\n",
    );
    let affinity = marker
        .deployment_affinity()
        .expect("the marker registers the check");
    assert!(affinity.flags_for("gpt-4o").is_empty());
    let plugins = sourced(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n        deployment_affinity: true\n        plugins: [policy.plugins.budget]\n",
    );
    assert!(plugins.deployment_affinity().is_none());
}

// add_optional_pre_call_checks builds EncryptedContentAffinityCheck with the global switch on when the config list names it
#[test]
fn encrypted_affinity_a_config_list_naming_it_builds_the_check() {
    let services = services(&["encrypted_content_affinity"]);
    let listed = services
        .responses_affinity()
        .expect("the list builds the check");
    assert!(listed.enable_global_affinity);
    assert!(listed.model_group_affinity_config.is_empty());
    let grouped = sourced(GROUPED_LISTED);
    let with_groups = grouped
        .responses_affinity()
        .expect("the list builds the check");
    assert!(with_groups.enable_global_affinity);
    assert!(with_groups.has_group_affinity_enabled());
}

// Router.__init__ calls add_optional_pre_call_checks only for a set list, so a group naming the check builds nothing on its own
#[test]
fn encrypted_affinity_a_group_only_config_without_a_list_builds_nothing() {
    let services = sourced(GROUPED);
    assert!(services.responses_affinity().is_none());
    assert!(!services.optional.reconcile(None));
    assert!(services.responses_affinity().is_none());
    // the first applied list runs add_optional_pre_call_checks, which builds the check for the group alone
    assert!(reconciled(&services, &PROMPT_CACHING));
    let settings = services
        .responses_affinity()
        .expect("the group builds the check once a list is applied");
    assert!(!settings.enable_global_affinity);
    assert!(settings.enabled_for_group("gpt-4o"));
    assert!(!settings.enabled_for_group("claude"));
}

// set_optional_pre_call_checks removes the check when the applied list leaves it out, and a group naming it builds it again with the global switch off
#[test]
fn encrypted_affinity_an_applied_list_without_it_drops_the_check() {
    let services = services(&["encrypted_content_affinity"]);
    assert!(reconciled(&services, &PROMPT_CACHING));
    assert!(services.responses_affinity().is_none());
    let grouped = sourced(GROUPED_LISTED);
    assert!(reconciled(&grouped, &PROMPT_CACHING));
    let settings = grouped
        .responses_affinity()
        .expect("the group builds the check again");
    assert!(!settings.enable_global_affinity);
    assert!(settings.enabled_for_group("gpt-4o"));
}

// a later list naming the check builds it again with the global switch on, and an existing check only ORs the switch in
#[test]
fn encrypted_affinity_a_list_naming_it_again_rebuilds_the_check() {
    let services = services(&["encrypted_content_affinity"]);
    assert!(reconciled(&services, &RATE_LIMITS));
    assert!(services.responses_affinity().is_none());
    assert!(reconciled(&services, &ENCRYPTED));
    let rebuilt = services
        .responses_affinity()
        .expect("the list builds the check again");
    assert!(rebuilt.enable_global_affinity);
    let grouped = sourced(GROUPED);
    assert!(reconciled(&grouped, &PROMPT_CACHING));
    assert!(reconciled(&grouped, &ENCRYPTED));
    let switched = grouped
        .responses_affinity()
        .expect("the list turns the global switch on");
    assert!(switched.enable_global_affinity);
}
