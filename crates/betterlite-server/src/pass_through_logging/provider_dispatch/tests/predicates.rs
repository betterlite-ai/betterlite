#[test]
fn predicate_vertex_method_route_requires_the_colon() {
    assert!(is_vertex_route(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/publishers/google/models/gemini:predict"
    ));
    assert!(!is_vertex_route(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/publishers/google/models/gemini/predict"
    ));
}

#[test]
fn predicate_vertex_resource_route_matches_without_a_colon() {
    assert!(is_vertex_route(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/batchPredictionJobs/123"
    ));
}

#[test]
fn predicate_vertex_interactions_path_is_anchored_at_the_end() {
    assert!(is_vertex_route(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/interactions"
    ));
    assert!(!is_vertex_route(
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/interactions/abc"
    ));
}

#[test]
fn predicate_gemini_route_requires_the_gemini_provider() {
    let route =
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:generateContent";
    assert!(is_gemini_route(route, Some("gemini")));
    assert!(!is_gemini_route(route, None));
    assert!(!is_gemini_route(route, Some("vertex_ai")));
}

#[test]
fn predicate_gemini_route_matches_its_tracked_and_interactions_paths() {
    assert!(is_gemini_route(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:predictLongRunning",
        Some("gemini")
    ));
    assert!(is_gemini_route(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5/interactions",
        Some("gemini")
    ));
    assert!(!is_gemini_route(
        "https://generativelanguage.googleapis.com/v1beta/models",
        Some("gemini")
    ));
}

#[test]
fn predicate_openai_route_rejects_an_empty_route_and_a_foreign_host() {
    assert!(!is_openai_route(""));
    assert!(is_openai_route(
        "https://api.openai.com/v1/chat/completions"
    ));
    assert!(!is_openai_route(
        "https://example.invalid/v1/chat/completions"
    ));
}

#[test]
fn predicate_openai_route_requires_an_azure_path_marker_on_azure_hosts() {
    assert!(is_openai_route(
        "https://eastus.api.cognitiveservices.azure.com/openai/deployments/d/chat/completions?api-version=2024-02-01"
    ));
    assert!(is_openai_route(
        "https://eastus.api.cognitiveservices.azure.com/v1/chat/completions"
    ));
    assert!(!is_openai_route(
        "https://eastus.api.cognitiveservices.azure.com/speech/recognition/conversation/cognitiveservices/v1"
    ));
}

#[rstest]
#[case::chat_completions("https://api.openai.com/v1/chat/completions")]
#[case::embeddings("https://api.openai.com/v1/embeddings")]
#[case::image_generation("https://api.openai.com/v1/images/generations")]
#[case::image_editing("https://api.openai.com/v1/images/edits")]
#[case::responses("https://api.openai.com/v1/responses")]
fn predicate_supported_endpoint_accepts_the_five_openai_routes(#[case] route: &str) {
    assert!(is_supported_openai_endpoint(route), "{route}");
}

#[test]
fn predicate_supported_endpoint_rejects_other_openai_routes() {
    assert!(!is_supported_openai_endpoint(
        "https://api.openai.com/v1/models"
    ));
    assert!(!is_supported_openai_endpoint(
        "https://api.openai.com/v1/files"
    ));
}

#[test]
fn predicate_tinyfish_route_matches_the_provider_name() {
    assert!(is_tinyfish_route(
        "https://example.invalid/anything",
        Some("tinyfish")
    ));
    assert!(!is_tinyfish_route(
        "https://example.invalid/anything",
        Some("openai")
    ));
}

#[test]
fn predicate_tinyfish_route_matches_the_resolved_agent_host() {
    let route = format!("{}/v1/automation/run", resolve_tinyfish_api_base());
    assert!(is_tinyfish_route(&route, Some("openai")));
}
