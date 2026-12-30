use betterlite_openai::embedding::EmbeddingVector;
use betterlite_prompts::arguments::json::Object;

use super::super::fixture::{Reply, Run, fixture_probe, object, run};
use super::super::support::{batch, titan_body, vector};
use crate::bedrock_embedding_io::response::PromptTokenCounts;
use crate::embedding_call::error::EmbeddingCallError;

pub(super) fn titan_per_item_input() {
    the_four_exact_ids_build_their_bodies();
    one_body_per_input_in_order();
    another_amazon_model_unmaps();
    response_model_ignores_model_id();
    v2_reads_the_binary_vector();
    multimodal_counts_images();
}

fn the_four_exact_ids_build_their_bodies() {
    for model in [
        "amazon.titan-embed-text-v1",
        "amazon.titan-embed-g1-text-02",
    ] {
        let outcome = with_dimensions(model);
        assert_eq!(outcome.body(), object("{\"inputText\":\"hi\"}"));
    }
    let v2 = with_dimensions("amazon.titan-embed-text-v2:0");
    assert_eq!(
        v2.body(),
        object("{\"inputText\":\"hi\",\"User\":\"bob\",\"dimensions\":256}")
    );
    let multimodal = with_dimensions("amazon.titan-embed-image-v1");
    assert_eq!(
        multimodal.body(),
        object("{\"inputText\":\"hi\",\"dimensions\":256,\"User\":\"bob\"}")
    );
}

fn with_dimensions(model: &str) -> Run {
    let mut probe = fixture_probe();
    probe.model = model.to_owned();
    probe.input = vec![String::from("hi")];
    probe.optional_params = vec![
        ("aws_access_key_id", "\"AKIAIOSFODNN7EXAMPLE\""),
        (
            "aws_secret_access_key",
            "\"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\"",
        ),
        ("aws_region_name", "\"us-east-1\""),
        ("dimensions", "256"),
        ("user", "\"alice\""),
        ("User", "\"bob\""),
    ];
    probe.replies = vec![Reply::ok(&titan_body("[0.5]", 1))];
    run(&probe)
}

fn sent_body(run: &Run, index: usize) -> Object {
    serde_json::from_slice(&run.factory_requests[index].body).expect("the sent body is an object")
}

fn one_body_per_input_in_order() {
    let mut outcome_probe = fixture_probe();
    outcome_probe.input = vec![String::from("a"), String::from("b")];
    outcome_probe.replies = vec![
        Reply::ok(&titan_body("[1.0]", 2)),
        Reply::ok(&titan_body("[2.0]", 3)),
    ];
    let outcome = run(&outcome_probe);
    assert_eq!(outcome.factory_requests.len(), 2);
    assert_eq!(sent_body(&outcome, 0), object("{\"inputText\":\"a\"}"));
    assert_eq!(sent_body(&outcome, 1), object("{\"inputText\":\"b\"}"));
    assert_eq!(
        vector(&batch(outcome.response()).data[0].embedding),
        [1.0_f64]
    );
}

fn another_amazon_model_unmaps() {
    let mut outcome_probe = fixture_probe();
    outcome_probe.model = String::from("amazon.titan-embed-text-v3");
    outcome_probe.optional_params = vec![
        ("aws_access_key_id", "\"AKIAIOSFODNN7EXAMPLE\""),
        (
            "aws_secret_access_key",
            "\"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\"",
        ),
        ("aws_region_name", "\"us-east-1\""),
        (
            "aws_bedrock_runtime_endpoint",
            "\"https://runtime.example.test\"",
        ),
    ];
    let outcome = run(&outcome_probe);
    assert!(matches!(outcome.error(), EmbeddingCallError::Unmapped));
    assert_eq!(
        outcome.error().to_string(),
        "Unable to map Bedrock request to provider"
    );
    assert!(outcome.factory_requests.is_empty());
    assert!(
        !outcome
            .remaining
            .contains_key("aws_bedrock_runtime_endpoint")
    );
}

fn response_model_ignores_model_id() {
    let mut outcome_probe = fixture_probe();
    outcome_probe.optional_params = vec![
        ("aws_access_key_id", "\"AKIAIOSFODNN7EXAMPLE\""),
        (
            "aws_secret_access_key",
            "\"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\"",
        ),
        ("aws_region_name", "\"us-east-1\""),
        ("model_id", "\"custom-model\""),
    ];
    outcome_probe.replies = vec![Reply::ok(&titan_body("[0.5]", 1))];
    let outcome = run(&outcome_probe);
    assert_eq!(
        batch(outcome.response()).model,
        "amazon.titan-embed-text-v1"
    );
    assert_eq!(
        outcome.posted().url,
        "https://bedrock-runtime.us-east-1.amazonaws.com/model/custom-model/invoke"
    );
}

fn v2_reads_the_binary_vector() {
    let mut outcome_probe = fixture_probe();
    outcome_probe.model = String::from("amazon.titan-embed-text-v2:0");
    outcome_probe.replies = vec![Reply::ok(
        "{\"embeddingsByType\":{\"binary\":\"QUJD\"},\"inputTextTokenCount\":2}",
    )];
    let outcome = run(&outcome_probe);
    let reply = batch(outcome.response());
    match &reply.data[0].embedding {
        EmbeddingVector::Base64(encoded) => assert_eq!(encoded, "QUJD"),
        EmbeddingVector::Floats(_) | EmbeddingVector::Score(_) => {
            panic!("the binary reply keeps its encoded vector")
        }
    }
    assert_eq!(reply.usage.prompt_tokens, 2);
}

fn multimodal_counts_images() {
    let mut outcome_probe = fixture_probe();
    outcome_probe.model = String::from("amazon.titan-embed-image-v1");
    outcome_probe.input = vec![String::from("data:image/png;base64,AAAA")];
    outcome_probe.replies = vec![Reply::ok(&titan_body("[0.5]", 1))];
    let outcome = run(&outcome_probe);
    assert_eq!(outcome.body(), object("{\"inputImage\":\"AAAA\"}"));
    assert_eq!(
        batch(outcome.response()).usage.prompt_tokens_details,
        Some(PromptTokenCounts {
            image_count: Some(1),
            query_count: None,
        })
    );
}
