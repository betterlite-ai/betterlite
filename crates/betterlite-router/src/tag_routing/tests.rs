#![cfg(test)]

mod behaviors;
mod boundaries;
mod support;

use rstest::rstest;

#[rstest]
#[case::request_true_enables(behaviors::request_true_enables)]
#[case::request_false_cannot_disable(behaviors::request_false_cannot_disable)]
#[case::group_override_enables(behaviors::group_override_enables)]
#[case::a_group_false_overrides_the_router_default(
    behaviors::a_group_false_overrides_the_router_default
)]
#[case::a_request_true_beats_a_group_false(behaviors::a_request_true_beats_a_group_false)]
#[case::router_default_enables(behaviors::router_default_enables)]
#[case::disabled_filtering_keeps_the_pool(behaviors::disabled_filtering_keeps_the_pool)]
#[case::no_metadata_bucket_uses_default_tags(behaviors::no_metadata_bucket_uses_default_tags)]
#[case::empty_metadata_bucket_uses_default_tags(behaviors::empty_metadata_bucket_uses_default_tags)]
#[case::match_any_false_requires_every_tag(behaviors::match_any_false_requires_every_tag)]
#[case::excluded_tags_drop_from_the_default_pool(
    behaviors::excluded_tags_drop_from_the_default_pool
)]
#[case::required_tags_keep_only_their_carriers(behaviors::required_tags_keep_only_their_carriers)]
#[case::default_tags_fill_a_positive_filter_with_no_match(
    behaviors::default_tags_fill_a_positive_filter_with_no_match
)]
#[case::diagnostic_records_the_first_match(behaviors::diagnostic_records_the_first_match)]
#[case::an_existing_diagnostic_stays(behaviors::an_existing_diagnostic_stays)]
#[case::user_agent_regex_selects_a_deployment(behaviors::user_agent_regex_selects_a_deployment)]
#[case::consumed_tags_leave_the_request(behaviors::consumed_tags_leave_the_request)]
#[case::a_stamp_for_another_group_keeps_the_tags(
    behaviors::a_stamp_for_another_group_keeps_the_tags
)]
#[case::inherited_required_tags_stay_protected(behaviors::inherited_required_tags_stay_protected)]
#[case::no_inherited_provenance_discards_the_constraint(
    behaviors::no_inherited_provenance_discards_the_constraint
)]
#[case::an_unknown_required_tag_blocks_fail_open(
    behaviors::an_unknown_required_tag_blocks_fail_open
)]
#[case::a_known_positive_tag_without_a_healthy_match_fails_closed(
    behaviors::a_known_positive_tag_without_a_healthy_match_fails_closed
)]
#[case::an_unknown_positive_tag_takes_the_defaults(
    behaviors::an_unknown_positive_tag_takes_the_defaults
)]
#[case::fail_open_returns_the_trusted_default_pool(
    behaviors::fail_open_returns_the_trusted_default_pool
)]
#[case::fail_open_absent_raises_the_tag_error(behaviors::fail_open_absent_raises_the_tag_error)]
#[case::the_pinned_policy_defaults_leave_filtering_off(
    behaviors::the_pinned_policy_defaults_leave_filtering_off
)]
fn tag_routing_behaviors(#[case] case: fn()) {
    case();
}

#[rstest]
#[case::an_empty_healthy_pool_keeps_itself(boundaries::an_empty_healthy_pool_keeps_itself)]
#[case::missing_request_kwargs_keep_the_pool(boundaries::missing_request_kwargs_keep_the_pool)]
#[case::a_prefix_confirmation_blocks_the_unknown_rule(
    boundaries::a_prefix_confirmation_blocks_the_unknown_rule
)]
#[case::an_unconfirmed_required_tag_hides_the_answer(
    boundaries::an_unconfirmed_required_tag_hides_the_answer
)]
#[case::a_non_object_metadata_bucket_reads_as_untagged(
    boundaries::a_non_object_metadata_bucket_reads_as_untagged
)]
#[case::untagged_without_defaults_keeps_the_pool(
    boundaries::untagged_without_defaults_keeps_the_pool
)]
#[case::the_routing_request_tags_key_replaces_tags(
    boundaries::the_routing_request_tags_key_replaces_tags
)]
#[case::a_regex_deployment_without_a_user_agent_keeps_the_pool(
    boundaries::a_regex_deployment_without_a_user_agent_keeps_the_pool
)]
#[case::inherited_tags_are_merged_once_in_order(
    boundaries::inherited_tags_are_merged_once_in_order
)]
#[case::nested_litellm_params_are_the_tag_fallback(
    boundaries::nested_litellm_params_are_the_tag_fallback
)]
#[case::the_first_group_override_wins(boundaries::the_first_group_override_wins)]
#[case::a_consumed_stamp_error_renders_a_list(boundaries::a_consumed_stamp_error_renders_a_list)]
#[case::a_non_string_user_agent_builds_no_header(
    boundaries::a_non_string_user_agent_builds_no_header
)]
#[case::render_tags_quotes_and_separates_like_python(
    boundaries::render_tags_quotes_and_separates_like_python
)]
#[case::a_user_agent_without_regex_deployments_keeps_the_pool(
    boundaries::a_user_agent_without_regex_deployments_keeps_the_pool
)]
#[case::fail_open_keeps_only_the_inherited_required_carriers(
    boundaries::fail_open_keeps_only_the_inherited_required_carriers
)]
#[case::fail_open_keeps_the_pool_the_inherited_exclusion_allows(
    boundaries::fail_open_keeps_the_pool_the_inherited_exclusion_allows
)]
#[case::a_spec_projects_its_tags_and_flags(boundaries::a_spec_projects_its_tags_and_flags)]
fn tag_routing_boundaries(#[case] case: fn()) {
    case();
}
