use betterlite_router::semantic_math::MathError;
use betterlite_semantic::EmbedError;

use crate::mcp::semantic_filter::error::{
    FilterStage, SemanticFilterError, ToolFilterContextWindowError, is_context_window_error,
};

#[test]
fn a_context_window_message_on_an_embedding_error_is_detected() {
    let error = SemanticFilterError::Embedding(EmbedError::Other(String::from(
        "This model's maximum context length is 4096 tokens",
    )));
    assert!(is_context_window_error(&error));
}

#[test]
fn a_context_window_message_on_an_http_error_is_detected() {
    let error = SemanticFilterError::Embedding(EmbedError::Http {
        status_code: 400,
        detail: String::from("input tokens exceed the configured limit"),
    });
    assert!(is_context_window_error(&error));
}

#[test]
fn a_context_window_match_is_case_insensitive() {
    let error = SemanticFilterError::Embedding(EmbedError::Other(String::from(
        "THIS MODEL'S MAXIMUM CONTEXT LENGTH IS 4096 TOKENS",
    )));
    assert!(is_context_window_error(&error));
}

#[test]
fn an_unrelated_embedding_error_is_not_a_context_window_error() {
    let error = SemanticFilterError::Embedding(EmbedError::Other(String::from(
        "the connector refused the request",
    )));
    assert!(!is_context_window_error(&error));
}

#[test]
fn a_math_error_is_not_a_context_window_error() {
    let error = SemanticFilterError::Math(MathError::ZeroNorm { index: 0 });
    assert!(!is_context_window_error(&error));
}

#[test]
fn the_string_above_max_length_exclusion_wins() {
    let error = SemanticFilterError::Embedding(EmbedError::Other(String::from(
        "string too long. expected a string with maximum length 100, string_above_max_length",
    )));
    assert!(!is_context_window_error(&error));
}

#[test]
fn the_build_stage_message_is_exact() {
    let error = ToolFilterContextWindowError::new(
        "text-embedding-3-small",
        FilterStage::Build,
        String::from("upstream said no"),
    );
    assert_eq!(
        error.to_string(),
        "MCP semantic tool filtering could not run: embedding model 'text-embedding-3-small' exceeded its context window while embedding the MCP tool descriptions during semantic router build. The request was blocked instead of silently passing all tools through. Switch to an embedding model with a larger context window, or disable semantic tool filtering."
    );
    assert_eq!(error.embedding_model, "text-embedding-3-small");
    assert_eq!(error.original_error, "upstream said no");
}

#[test]
fn the_request_stage_message_names_the_request_work() {
    let error = ToolFilterContextWindowError::new(
        "embedding-model",
        FilterStage::Request,
        String::from("too long"),
    );
    let message = error.to_string();
    assert!(
        message
            .contains("while embedding the user query or the MCP tool descriptions being indexed.")
    );
    assert!(message.contains("embedding model 'embedding-model'"));
}

#[test]
fn each_stage_renders_its_upstream_phrase() {
    assert_eq!(
        FilterStage::Build.to_string(),
        "the MCP tool descriptions during semantic router build"
    );
    assert_eq!(
        FilterStage::Request.to_string(),
        "the user query or the MCP tool descriptions being indexed"
    );
}
