#[test]
fn select_gemini_route_with_the_gemini_provider() {
    let route =
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:generateContent";
    assert_eq!(
        select_provider_branch(route, Some("gemini")),
        Some(ProviderBranch::Gemini)
    );
    assert_eq!(
        select_provider_branch(
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5/interactions",
            Some("gemini")
        ),
        Some(ProviderBranch::Gemini)
    );
}

#[test]
fn select_gemini_before_vertex_when_the_path_is_a_vertex_method() {
    let route =
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5:generateContent";
    assert_eq!(
        select_provider_branch(route, None),
        Some(ProviderBranch::Vertex)
    );
    assert_eq!(
        select_provider_branch(route, Some("vertex_ai")),
        Some(ProviderBranch::Vertex)
    );
}

#[test]
fn select_vertex_method_and_resource_routes() {
    assert_eq!(
        select_provider_branch(
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/publishers/google/models/gemini:predict",
            None
        ),
        Some(ProviderBranch::Vertex)
    );
    assert_eq!(
        select_provider_branch(
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/batchPredictionJobs/123",
            None
        ),
        Some(ProviderBranch::Vertex)
    );
    assert_eq!(
        select_provider_branch(
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/interactions",
            Some("vertex_ai")
        ),
        Some(ProviderBranch::Vertex)
    );
}

#[test]
fn select_anthropic_route() {
    assert_eq!(
        select_provider_branch("https://api.anthropic.com/v1/messages", None),
        Some(ProviderBranch::Anthropic)
    );
}

#[test]
fn select_anthropic_before_transcribe_when_the_path_contains_messages() {
    assert_eq!(
        select_provider_branch("https://transcribe.example/messages", Some("transcribe")),
        Some(ProviderBranch::Anthropic)
    );
}

#[test]
fn select_anthropic_before_azure_speech_when_the_path_contains_messages() {
    assert_eq!(
        select_provider_branch("https://transcribe.example/messages", Some("azure_speech")),
        Some(ProviderBranch::Anthropic)
    );
}

#[test]
fn select_cohere_routes_skip_the_embeddings_route() {
    assert_eq!(
        select_provider_branch("https://api.cohere.ai/v2/chat", None),
        Some(ProviderBranch::Cohere)
    );
    assert_eq!(
        select_provider_branch("https://api.cohere.ai/v1/embed", None),
        Some(ProviderBranch::Cohere)
    );
    assert_eq!(
        select_provider_branch("https://api.cohere.ai/v1/embeddings", None),
        None
    );
}

#[test]
fn select_openai_needs_a_supported_endpoint_on_its_host() {
    assert_eq!(
        select_provider_branch("https://api.openai.com/v1/chat/completions", None),
        Some(ProviderBranch::OpenAi)
    );
    assert_eq!(
        select_provider_branch("https://api.openai.com/v1/models", None),
        None
    );
}

#[test]
fn select_cursor_by_provider_or_host() {
    assert_eq!(
        select_provider_branch("https://proxy.example/v0/agents", Some("cursor")),
        Some(ProviderBranch::Cursor)
    );
    assert_eq!(
        select_provider_branch("https://api.cursor.com/v0/me", None),
        Some(ProviderBranch::Cursor)
    );
}

#[test]
fn select_provider_only_routes() {
    assert_eq!(
        select_provider_branch("https://example.invalid/request", Some("comprehendmedical")),
        Some(ProviderBranch::ComprehendMedical)
    );
    assert_eq!(
        select_provider_branch("https://example.invalid/request", Some("tinyfish")),
        Some(ProviderBranch::Tinyfish)
    );
    assert_eq!(
        select_provider_branch("https://example.invalid/request", Some("transcribe")),
        Some(ProviderBranch::Transcribe)
    );
}

#[test]
fn select_azure_speech_host_is_not_an_openai_route() {
    let route = "https://eastus.api.cognitiveservices.azure.com/speech/recognition/conversation/cognitiveservices/v1";
    assert_eq!(select_provider_branch(route, None), None);
    assert_eq!(
        select_provider_branch(route, Some("azure_speech")),
        Some(ProviderBranch::AzureSpeech)
    );
}

#[test]
fn select_typesafe_by_provider_and_openrouter_decisions() {
    assert_eq!(
        select_provider_branch("https://example.invalid/request", Some("typesafe")),
        Some(ProviderBranch::Typesafe)
    );
    assert_eq!(
        select_provider_branch(
            "https://openrouter.ai/api/v1/alpha/decisions",
            Some("openrouter")
        ),
        Some(ProviderBranch::Typesafe)
    );
    assert_eq!(
        select_provider_branch(
            "https://openrouter.ai/api/v1/chat/completions",
            Some("openrouter")
        ),
        None
    );
}

#[test]
fn select_typesafe_before_vertex_ai_live() {
    let route = "https://proxy.example/vertex_ai/live";
    assert_eq!(
        select_provider_branch(route, Some("typesafe")),
        Some(ProviderBranch::Typesafe)
    );
    assert_eq!(
        select_provider_branch(route, None),
        Some(ProviderBranch::VertexAiLive)
    );
}

#[test]
fn select_deepgram_listen_route() {
    assert_eq!(
        select_provider_branch("https://api.deepgram.com/deepgram/v1/listen", None),
        Some(ProviderBranch::DeepgramListen)
    );
    assert_eq!(
        select_provider_branch("https://api.deepgram.com/deepgram/v1/speak", None),
        None
    );
}

#[test]
fn select_fal_ai_by_provider() {
    assert_eq!(
        select_provider_branch("https://queue.fal.run/fal-ai/flux", Some("fal_ai")),
        Some(ProviderBranch::FalAi)
    );
}

#[test]
fn select_unknown_and_empty_routes_have_no_branch() {
    assert_eq!(
        select_provider_branch("https://example.invalid/request", None),
        None
    );
    assert_eq!(select_provider_branch("", None), None);
}
