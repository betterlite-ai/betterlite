#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::image_edits::file::ImageEditFile;
use serde_json::Number;

use crate::api::image_routes::ImageCalls;
use crate::api::image_routes::operations::tests::{answering, body, calls, loaded};
use crate::routing::simple_shuffle::pick_deployment;

const OPENAI_REPLY: &str =
    r#"{"created":7,"data":[{"b64_json":"aGVsbG8="}],"usage":{"total_tokens":3}}"#;

async fn edited(
    calls: &ImageCalls,
    options: &ImageParams,
) -> Result<ImageEditResult, ImageRouteFailure> {
    let deployment = pick_deployment(&calls.executor, "image-model")
        .expect("the deployment")
        .clone();
    let image = [ImageEditFile {
        content: b"abc".to_vec(),
        name: None,
    }];
    let files = ImageEditFiles {
        image: Some(&image),
        mask: None,
    };
    EditPort::edit(calls, deployment, Some("repaint the door"), files, options).await
}

fn one_image() -> ImageParams {
    ImageParams::from([(String::from("n"), Json::Number(Number::from(1_u8)))])
}

// a form text field as betterlite-http writes it: the disposition, a blank line, the value
fn field(name: &str, value: &str) -> String {
    format!("name=\"{name}\"\r\n\r\n{value}\r\n")
}

// the OpenAI SDK's multipart edit still goes to the deployment's base with its key, and the route answers the raw body
#[tokio::test]
async fn edit_route_openai_edit_sends_the_sdk_multipart_request() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded("openai/gpt-image-1", Some(&base), Some("sk-openai")),
        BTreeMap::new(),
    );
    let answer = edited(&route, &one_image()).await.expect("the edit");
    assert_eq!(answer.body, body(OPENAI_REPLY));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/edits HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-openai"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("model", "gpt-image-1")));
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(sent.body.contains(&field("n", "1")));
    assert!(
        sent.body
            .contains("name=\"image[]\"; filename=\"image.png\"")
    );
    assert!(!sent.body.contains("sk-openai"));
}

// a tag the route has no provider for answers B999's missing-config error before any send
#[tokio::test]
async fn edit_route_recraft_edit_answers_the_missing_config_error() {
    let route = calls(
        &loaded(
            "recraft/recraftv3",
            Some("http://127.0.0.1:9"),
            Some("sk-recraft"),
        ),
        BTreeMap::new(),
    );
    let Err(failure) = edited(&route, &one_image()).await else {
        panic!("recraft edits are not wired");
    };
    assert!(
        failure
            .message
            .contains("image edit is not supported for recraft"),
        "{}",
        failure.message
    );
}
