use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::pass_through_credentials::ProviderResolver;
use crate::passthrough_vertex_live::LiveModelPort;
use crate::passthrough_vertex_live::rewriter::{alias_to_upstream, build_setup_rewriter};

use super::support::{deployment, models, prefix_providers};

fn unknown_providers() -> ProviderResolver {
    Arc::new(|_model: &str, _custom_llm_provider: Option<&str>| None)
}

fn rewrite(models: Option<Arc<dyn LiveModelPort>>, setup_model: &str) -> String {
    let rewriter = build_setup_rewriter(
        "p".to_owned(),
        "us-central1".to_owned(),
        models,
        prefix_providers(),
    );
    rewriter(setup_model)
}

#[test]
fn rewriter_leaves_a_projects_path_alone() {
    let aliased: Arc<dyn LiveModelPort> =
        models(vec![deployment("projects/x", Some("vertex_ai/other"))]);
    let path = "projects/q/locations/europe-west4/publishers/google/models/gemini-live-2.5-flash";
    assert_eq!(rewrite(Some(aliased), path), path);
}

#[test]
fn rewriter_without_router_prefixes_a_bare_model() {
    assert_eq!(
        rewrite(None, "gemini-live-2.5-flash"),
        "projects/p/locations/us-central1/publishers/google/models/gemini-live-2.5-flash"
    );
}

#[test]
fn rewriter_resolves_an_alias_through_the_first_matching_deployment() {
    let router: Arc<dyn LiveModelPort> = models(vec![
        deployment("other", Some("vertex_ai/not-this")),
        deployment("live-alias", Some("vertex_ai/gemini-live-2.5-flash")),
        deployment("live-alias", Some("vertex_ai/second-match")),
    ]);
    assert_eq!(
        rewrite(Some(Arc::clone(&router)), "live-alias"),
        "projects/p/locations/us-central1/publishers/google/models/gemini-live-2.5-flash"
    );
    assert_eq!(
        rewrite(Some(router), "models/live-alias"),
        "projects/p/locations/us-central1/publishers/google/models/gemini-live-2.5-flash"
    );
}

#[test]
fn rewriter_stops_at_a_first_match_without_a_model() {
    let router: Arc<dyn LiveModelPort> = models(vec![
        deployment("live-alias", None),
        deployment("live-alias", Some("vertex_ai/gemini-live-2.5-flash")),
    ]);
    assert_eq!(
        rewrite(Some(router), "live-alias"),
        "projects/p/locations/us-central1/publishers/google/models/live-alias"
    );
}

#[test]
fn rewriter_reads_the_model_list_on_every_setup_frame() {
    let router = models(vec![deployment("live-alias", Some("vertex_ai/m"))]);
    let port_handle = Arc::clone(&router);
    let port: Arc<dyn LiveModelPort> = port_handle;
    let rewriter = build_setup_rewriter(
        "p".to_owned(),
        "l".to_owned(),
        Some(port),
        prefix_providers(),
    );
    let expected = "projects/p/locations/l/publishers/google/models/m";
    assert_eq!(rewriter("live-alias"), expected);
    assert_eq!(rewriter("models/live-alias"), expected);
    assert_eq!(router.reads.load(Ordering::SeqCst), 2);
}

#[test]
fn rewriter_keeps_an_empty_token_project() {
    let rewriter = build_setup_rewriter(
        String::new(),
        "us-central1".to_owned(),
        None,
        prefix_providers(),
    );
    assert_eq!(
        rewriter("gemini-live-2.5-flash"),
        "projects//locations/us-central1/publishers/google/models/gemini-live-2.5-flash"
    );
}

#[test]
fn rewriter_alias_strips_the_provider_prefix_once() {
    let router = models(vec![deployment(
        "live-alias",
        Some("vertex_ai/vertex_ai/m"),
    )]);
    assert_eq!(
        alias_to_upstream("live-alias", Some(&*router), &prefix_providers()),
        "vertex_ai/m"
    );
}

#[test]
fn rewriter_alias_strips_only_a_leading_provider() {
    let router = models(vec![deployment("live-alias", Some("gemini/x-vertex_ai/m"))]);
    assert_eq!(
        alias_to_upstream("live-alias", Some(&*router), &prefix_providers()),
        "x-vertex_ai/m"
    );
}

#[test]
fn rewriter_alias_keeps_the_upstream_when_provider_resolution_fails() {
    let router = models(vec![deployment("live-alias", Some("vertex_ai/m"))]);
    assert_eq!(
        alias_to_upstream("live-alias", Some(&*router), &unknown_providers()),
        "vertex_ai/m"
    );
}

#[test]
fn rewriter_alias_without_router_or_match_returns_the_input() {
    let router = models(vec![deployment("other", Some("vertex_ai/m"))]);
    assert_eq!(
        alias_to_upstream("models/live-alias", Some(&*router), &prefix_providers()),
        "models/live-alias"
    );
    assert_eq!(
        alias_to_upstream("models/live-alias", None, &prefix_providers()),
        "models/live-alias"
    );
}
