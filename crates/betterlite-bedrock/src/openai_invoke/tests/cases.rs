#![cfg(test)]

use super::support::{Capabilities, Fetcher, IMAGE, body, catalog, config, mapped};
use super::url as request_url;
use crate::model_routes::ParamMap;
use crate::openai_invoke::Surface;
use crate::openai_invoke::body::TransformMode;
use crate::openai_invoke::params::{MappingError, supported_params};
use crate::openai_invoke::stream::{ResponseStream, StreamInput};
use crate::openai_invoke::urls::{model_id, region_from_path};

pub(super) fn model() {
    assert_eq!(model_id("bedrock/openai/openai/model"), "openai/model");
    assert_eq!(
        request_url(
            Surface::Invoke,
            "bedrock/openai/arn:aws:bedrock:eu-west-1:123:imported-model/id",
            Some("https://base/"),
            "{}",
            true
        ),
        "https://base//model/arn:aws:bedrock:eu-west-1:123:imported-model%2Fid/invoke-with-response-stream"
    );
    assert_eq!(
        request_url(
            Surface::Invoke,
            "other/openai/m",
            Some("https://base"),
            r#"{"aws_bedrock_runtime_endpoint":"https://proxy"}"#,
            false
        ),
        "https://base/model/other/openai/m/invoke"
    );
}

pub(super) fn url() {
    assert_eq!(
        request_url(
            Surface::Runtime,
            "m",
            Some("https://base"),
            r#"{"aws_bedrock_runtime_endpoint":"https://proxy/openai/v1///"}"#,
            false
        ),
        "https://proxy/openai/v1/chat/completions"
    );
    assert_eq!(
        request_url(
            Surface::Runtime,
            "m",
            None,
            r#"{"aws_bedrock_runtime_endpoint":"https://proxy/openai/v1/chat/completions/"}"#,
            false
        ),
        "https://proxy/openai/v1/chat/completions"
    );
    assert_eq!(
        request_url(
            Surface::Runtime,
            "m",
            None,
            r#"{"aws_bedrock_runtime_endpoint":12}"#,
            false
        ),
        "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1/chat/completions"
    );
}

pub(super) fn region() {
    let options = serde_json::from_str(r#"{"aws_region_name":null,"other":0}"#).unwrap();
    let copied = region_from_path(&options, "bedrock/chat_completions/us-east-1/m").unwrap();
    assert_eq!(
        copied.get("aws_region_name").unwrap().get(),
        "\"us-east-1\""
    );
    assert_eq!(options.get("aws_region_name").unwrap().get(), "null");
    let unknown = region_from_path(&options, "bedrock/us/m").unwrap();
    assert_eq!(unknown.get("aws_region_name").unwrap().get(), "null");
}

pub(super) async fn tokens() {
    let result = mapped(
        "m",
        r#"{"max_tokens":0,"max_completion_tokens":null}"#,
        r#"{"custom":"keep"}"#,
        [false; 3],
    )
    .await
    .unwrap();
    let expected: ParamMap =
        serde_json::from_str(r#"{"max_completion_tokens":null,"custom":"keep"}"#).unwrap();
    assert_eq!(result, expected);
}

pub(super) async fn refused() {
    let bad = mapped(
        "openai.gpt-5.6",
        r#"{"reasoning_effort":false,"temperature":0}"#,
        "{}",
        [false; 3],
    )
    .await
    .unwrap_err();
    assert!(matches!(bad, MappingError::Effort { kind: "bool", .. }));
    let refused = mapped("openai.gpt-5.6", r#"{"temperature":0}"#, "{}", [false; 3])
        .await
        .unwrap_err();
    assert!(matches!(refused, MappingError::Refused { .. }));
    assert_eq!(
        mapped(
            "xai.grok",
            r#"{"reasoning_effort":"none"}"#,
            "{}",
            [false; 3]
        )
        .await
        .unwrap(),
        ParamMap::new()
    );
}

pub(super) async fn invoke() {
    let result = body(
        Surface::Invoke,
        TransformMode::Sync,
        IMAGE,
        r#"{"stream":true,"aws_access_key_id":"fixture-key","max_tokens":2,"custom":false}"#,
        &Fetcher::default(),
    )
    .await
    .unwrap();
    assert!(result.contains("http://fixture.test/image"));
    assert!(result.contains("eu-west-1/model"));
    assert!(result.contains("\"max_tokens\":2"));
    assert!(!result.contains("fixture-key"));
    assert!(!result.contains("stream"));
}

pub(super) async fn runtime() {
    assert!(Surface::Runtime.uses_async_transform());
    assert!(!Surface::Invoke.uses_async_transform());
    let base = config();
    let metadata = catalog();
    let supported =
        supported_params(&base, &metadata, "openai.gpt-oss", &mut Capabilities(true)).await;
    assert!(!supported.contains(&"n"));
    assert!(!supported.contains(&"logit_bias"));
    assert_eq!(supported.last(), Some(&"reasoning_effort"));
    let stream = ResponseStream::from(StreamInput {
        stream: vec!["first"],
        sync_stream: true,
        json_mode: None,
    });
    assert_eq!(stream.input.stream, vec!["first"]);
    assert!(stream.input.sync_stream);
    assert_eq!(stream.input.json_mode, None);
}
