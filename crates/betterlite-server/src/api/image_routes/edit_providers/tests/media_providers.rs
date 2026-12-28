#![cfg(test)]

use super::{
    OPENAI_ANSWER, OPENAI_REPLY, answering, body, edited, field, loaded, one_image, reads, recorded,
};
// a hosted vLLM edit posts OpenAI's form under the base's /v1 with the deployment's key, and reads no secret
#[tokio::test]
async fn edit_route_hosted_vllm_edit_posts_the_openai_form_under_v1() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded("hosted_vllm/qwen-image-edit", Some(&base), Some("vllm-key"));
    let (route, reader) = recorded(&config, &[]);
    let answer = edited(&route, &one_image()).await.expect("the edit");
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/edits HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer vllm-key"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("model", "qwen-image-edit")));
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(sent.body.contains(&field("n", "1")));
    assert!(
        sent.body
            .contains("name=\"image[]\"; filename=\"image.png\"")
    );
    assert!(reads(&reader).is_empty());
}
