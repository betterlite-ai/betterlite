#![cfg(test)]

mod behaviors;
mod boundaries;
mod budgets;
mod encrypted_affinity;
pub(crate) mod support;

use std::future::{Future, Ready, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;

use self::support::{
    Fixture, NoServices, RequestSetup, deployment, picked, run_route, seeded, text, with_info,
};
use crate::affinity_claims::identity::AffinityFlag;
use crate::context::RouteStage;
use crate::deployment_affinity::DeploymentAffinity;
use crate::deployment_affinity::tests::support::{
    Fixture as AffinityFixture, pin as affinity_pin, settings as affinity_settings, user_pin,
};
use crate::generalization_integration::model_generalizations::ModelGeneralizations;
use crate::prompt_affinity::service::PromptAffinity;
use crate::prompt_affinity::tests::support::{
    FakePins, MARKED_MESSAGES, cache_key, json_messages, messages, pin as prompt_pin,
    service as prompt_service,
};
use crate::router_core::services::RouteServices;
use crate::static_eligibility::rpm::{RpmCounts, RpmUsage};
use crate::strategy_dispatch::strategy::RoutingStrategy;

// A synchronous case, as the completed future the case table awaits.
fn settled(case: fn()) -> Ready<()> {
    case();
    ready(())
}

// a routing rule and a capability rule over the same backend model, as a cost map or a config names them
const GENERALIZATION_RULES: &str = r#"[{"pattern":"^openai/","model_info":{"litellm_provider":"acme"}},{"pattern":"^openai/","model_info":{"supports_vision":true,"max_tokens":100}}]"#;

// a router that carries installed rules
struct Generalized(ModelGeneralizations);

impl RouteServices for Generalized {
    fn model_generalizations(&self) -> Option<&ModelGeneralizations> {
        Some(&self.0)
    }
}

// the rules fill a deployment named by its id too, as get_model_info fills every registered deployment
async fn deployment_id_generalized() {
    let named = with_info(
        "gpt-4o",
        "a",
        &[],
        &[("supports_vision", Json::Bool(false))],
    );
    let services =
        Generalized(ModelGeneralizations::install(GENERALIZATION_RULES.as_bytes()).unwrap());
    let mut random = seeded();
    let result = run_route(
        &Fixture::plain(vec![named]),
        &RequestSetup::new("a"),
        &services,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
    .unwrap();
    assert_eq!(
        result.deployment.model_info.get("litellm_provider"),
        Some(&Json::Text(String::from("acme")))
    );
    assert_eq!(
        result.deployment.model_info.get("supports_vision"),
        Some(&Json::Bool(false))
    );
    assert!(matches!(
        result.deployment.model_info.get("max_tokens"),
        Some(Json::Number(number)) if number.as_u64() == Some(100)
    ));
}

// The B324 stage as the registered check: the router consults it once, and the caller's pin narrows the pool.
async fn deployment_affinity_narrows_the_pool() {
    let affinity = AffinityFixture::new(affinity_settings(&[AffinityFlag::Deployment]), &[]);
    affinity.seed(&user_pin("key"), &affinity_pin("a"), 600);
    let services = AffinityRegistered {
        affinity: affinity.service,
        prompt: None,
        affinity_calls: AtomicUsize::new(0),
        prompt_calls: AtomicUsize::new(0),
    };
    let fixture = Fixture::plain(vec![
        deployment("gpt-4o", "a", &[]),
        deployment("gpt-4o", "b", &[]),
    ]);
    let mut setup = RequestSetup::new("gpt-4o");
    setup.request_kwargs = Some(caller_arguments());
    let mut random = seeded();
    let result = run_route(
        &fixture,
        &setup,
        &services,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
    .unwrap();
    assert_eq!(picked(&result), "a");
    assert_eq!(services.affinity_calls.load(Ordering::SeqCst), 1);
}

// The deployment affinity callback is registered before the prompt caching one, so its pin decides when both match.
async fn deployment_affinity_narrows_before_prompt_affinity() {
    let affinity = AffinityFixture::new(affinity_settings(&[AffinityFlag::Deployment]), &[]);
    affinity.seed(&user_pin("key"), &affinity_pin("a"), 600);
    let pins = Arc::new(FakePins::default());
    pins.seed(
        &cache_key(&json_messages(MARKED_MESSAGES), None).unwrap(),
        prompt_pin("b"),
    );
    let services = AffinityRegistered {
        affinity: affinity.service,
        prompt: Some(prompt_service(pins, 2000, false)),
        affinity_calls: AtomicUsize::new(0),
        prompt_calls: AtomicUsize::new(0),
    };
    let fixture = Fixture::plain(vec![
        deployment("gpt-4o", "a", &[("model", text("claude-min"))]),
        deployment("gpt-4o", "b", &[("model", text("claude-min"))]),
    ]);
    let mut setup = RequestSetup::new("gpt-4o");
    setup.request_kwargs = Some(caller_arguments());
    setup.messages = Some(messages(MARKED_MESSAGES));
    let mut random = seeded();
    let result = run_route(
        &fixture,
        &setup,
        &services,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
    .unwrap();
    assert_eq!(picked(&result), "a");
    assert_eq!(services.affinity_calls.load(Ordering::SeqCst), 1);
    assert_eq!(services.prompt_calls.load(Ordering::SeqCst), 1);
}

// The router's services with both optional callbacks registered, each counting its consultations.
struct AffinityRegistered {
    affinity: DeploymentAffinity,
    prompt: Option<PromptAffinity>,
    affinity_calls: AtomicUsize,
    prompt_calls: AtomicUsize,
}

impl RouteServices for AffinityRegistered {
    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        self.affinity_calls.fetch_add(1, Ordering::SeqCst);
        Some(&self.affinity)
    }

    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        self.prompt_calls.fetch_add(1, Ordering::SeqCst);
        self.prompt.as_ref()
    }
}

fn caller_arguments() -> Object {
    serde_json::from_str(r#"{"metadata": {"user_api_key_hash": "key"}}"#).unwrap()
}

#[rstest]
#[case::weighted_pick(behaviors::weighted_pick())]
#[case::shared_pool_chat_and_embedding(behaviors::shared_pool_chat_and_embedding())]
#[case::callback_narrowed(behaviors::callback_narrowed())]
#[case::specific_deployment_pool(behaviors::specific_deployment_pool())]
#[case::pinned_short_circuit(behaviors::pinned_short_circuit())]
#[case::deployment_id_single(behaviors::deployment_id_single())]
#[case::deployment_id_generalized(deployment_id_generalized())]
#[case::excluded_drop(behaviors::excluded_drop())]
#[case::retry_skip_narrow(behaviors::retry_skip_narrow())]
#[case::retry_skip_keeps_pool(behaviors::retry_skip_keeps_pool())]
#[case::group_alias(behaviors::group_alias())]
#[case::model_alias_map(behaviors::model_alias_map())]
#[case::client_acquired(behaviors::client_acquired())]
#[case::healthy_pool(behaviors::healthy_pool())]
#[case::healthy_single(behaviors::healthy_single())]
#[case::healthy_blocked_pool(behaviors::healthy_blocked_pool())]
#[case::region_empties_pool(behaviors::region_empties_pool())]
#[case::region_skips_when_pre_call_disabled(behaviors::region_skips_when_pre_call_disabled())]
#[case::region_skips_when_uncountable(behaviors::region_skips_when_uncountable())]
#[case::rpm_drops_deployments_at_their_limit(behaviors::rpm_drops_deployments_at_their_limit())]
#[case::rpm_skips_without_pre_call_checks_or_input(
    behaviors::rpm_skips_without_pre_call_checks_or_input()
)]
#[case::rpm_runs_during_compaction(behaviors::rpm_runs_during_compaction())]
#[case::rpm_skipped_by_the_strategy(behaviors::rpm_skipped_by_the_strategy())]
#[case::rpm_reads_the_resolved_group(behaviors::rpm_reads_the_resolved_group())]
#[case::rpm_error_comes_before_the_context_window_error(
    behaviors::rpm_error_comes_before_the_context_window_error()
)]
#[case::rpm_without_a_limit_keeps_the_context_window_error(
    behaviors::rpm_without_a_limit_keeps_the_context_window_error()
)]
#[case::order_lowest_wins(behaviors::order_lowest_wins())]
#[case::order_after_blocked(behaviors::order_after_blocked())]
#[case::headers_attach_to_object(settled(behaviors::headers_attach_to_object))]
#[case::header_model_id_kept(settled(behaviors::header_model_id_kept))]
#[case::token_count_from_usage(settled(behaviors::token_count_from_usage))]
#[case::token_count_from_input_output(settled(behaviors::token_count_from_input_output))]
#[case::override_pre_call_bound(behaviors::override_pre_call_bound())]
#[case::override_pre_call_absent(behaviors::override_pre_call_absent())]
#[case::least_busy_picks_lowest_count(behaviors::least_busy_picks_lowest_count())]
#[case::each_strategy_counts_its_attempt(behaviors::each_strategy_counts_its_attempt())]
#[case::rpm_default_answers_no_usage(settled(route_services_default_answers_no_usage))]
#[tokio::test]
async fn router_core_behaviors<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}

#[rstest]
#[case::stage_cooldown_policy(boundaries::stage_skips(RouteStage::CooldownPolicy))]
#[case::stage_chat_stream_fallback(boundaries::stage_skips(RouteStage::ChatStreamFallback))]
#[case::model_rate_limit_rejects_the_pick(boundaries::model_rate_limit_rejects_the_pick())]
#[case::model_rate_limit_counts_the_pick(boundaries::model_rate_limit_counts_the_pick())]
#[case::model_rate_limit_rejects_the_named_deployment(
    boundaries::model_rate_limit_rejects_the_named_deployment()
)]
#[case::model_rate_limit_unconfigured_keeps_the_pick(
    boundaries::model_rate_limit_unconfigured_keeps_the_pick()
)]
#[case::model_rate_limit_unreadable_limit_keeps_the_pick(
    boundaries::model_rate_limit_unreadable_limit_keeps_the_pick()
)]
#[case::routing_group_priority_reaches_the_pick(
    boundaries::routing_group_priority_reaches_the_pick()
)]
#[case::routing_group_members_missing_from_the_pool_leave_none(
    boundaries::routing_group_members_missing_from_the_pool_leave_none()
)]
#[case::stage_routing_plugins(boundaries::stage_skips(RouteStage::RoutingPlugins))]
#[case::stage_responses_stream_fallback(boundaries::stage_skips(
    RouteStage::ResponsesStreamFallback
))]
#[case::least_busy_without_counters(boundaries::least_busy_without_counters())]
#[case::no_deployment_rate_limit(boundaries::no_deployment_rate_limit())]
#[case::no_deployment_all_in_cooldown(boundaries::no_deployment_all_in_cooldown())]
#[case::default_min_cooldown(settled(boundaries::default_min_cooldown))]
#[case::cancelled_callback(boundaries::cancelled_callback())]
#[case::deployment_affinity_narrows_the_pool(deployment_affinity_narrows_the_pool())]
#[case::deployment_affinity_narrows_before_prompt_affinity(
    deployment_affinity_narrows_before_prompt_affinity()
)]
#[case::prompt_affinity_narrows_the_pool(boundaries::prompt_affinity_narrows_the_pool())]
#[case::prompt_affinity_before_pre_call_checks(boundaries::prompt_affinity_before_pre_call_checks())]
#[case::empty_group(boundaries::empty_group())]
#[case::blocked_deployment(boundaries::blocked_deployment())]
#[case::blocked_pool(boundaries::blocked_pool())]
#[case::blocked_pool_empty(boundaries::blocked_pool_empty())]
#[case::healthy_catalog_error(boundaries::healthy_catalog_error())]
#[case::no_deployment_infinite_cooldown(boundaries::no_deployment_infinite_cooldown())]
#[case::context_window_after_blocked(boundaries::context_window_after_blocked())]
#[case::pre_call_disabled_keeps_over_window(boundaries::pre_call_disabled_keeps_over_window())]
#[case::compaction_keeps_over_window(boundaries::compaction_keeps_over_window())]
#[case::pre_call_uncountable_skips(boundaries::pre_call_uncountable_skips())]
#[case::response_format_empties_pool(boundaries::response_format_empties_pool())]
#[case::window_keeps_fitting_beside_rejected(boundaries::window_keeps_fitting_beside_rejected())]
#[case::environment_filtered_single(boundaries::environment_filtered_single())]
#[case::environment_filtered_pool(boundaries::environment_filtered_pool())]
#[case::web_search_filtered_pool(boundaries::web_search_filtered_pool())]
#[case::pinned_but_empty(boundaries::pinned_but_empty())]
#[case::pinned_pool_uses_strategy(boundaries::pinned_pool_uses_strategy())]
#[case::provider_budget(boundaries::provider_budget_has_no_selection())]
#[case::simple_shuffle_empty(boundaries::simple_shuffle_empty())]
#[case::weights_read_metrics(settled(boundaries::weights_read_metrics))]
#[case::headers_absent(settled(boundaries::headers_absent))]
#[case::headers_opaque(settled(boundaries::headers_opaque))]
#[case::headers_empty_model_id(settled(boundaries::headers_empty_model_id))]
#[case::header_empty_metadata_id(settled(boundaries::header_empty_metadata_id))]
#[case::headers_non_text_model_id(settled(boundaries::headers_non_text_model_id))]
#[case::headers_non_text_model_id_kept(settled(boundaries::headers_non_text_model_id_kept))]
#[case::headers_non_object_map(settled(boundaries::headers_non_object_map))]
#[case::header_dict_reads_existing(settled(boundaries::header_dict_reads_existing))]
#[case::token_count_absent_usage(settled(boundaries::token_count_absent_usage))]
#[case::token_count_zero_total(settled(boundaries::token_count_zero_total))]
#[case::token_count_non_numeric(settled(boundaries::token_count_non_numeric))]
#[tokio::test]
async fn router_core_boundaries<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}

// RouteServices::rpm_counts' default answers no usage for a router that overrides nothing
fn route_services_default_answers_no_usage() {
    assert_eq!(
        NoServices.rpm_counts("dep-1", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
}
