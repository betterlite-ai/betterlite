#![cfg(test)]
use super::*;
use rstest::rstest;

// the client reply a buffered 200 decodes to for a plain chat on this deployment
fn decoded_reply(model: &str, body: &str) -> Object {
    let deployment = listed(model);
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
        )
        .unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: body.as_bytes().to_vec(),
    });
    let OperationResult::Chat(reply) = XaiMistral.decode(&prepared, upstream).unwrap() else {
        panic!("expected a chat reply")
    };
    convert(reply).unwrap()
}

// mistral/chat/transformation.py moves the thinking blocks into reasoning_content before the client Message reads it
#[test]
fn mistral_thinking_reaches_reasoning_content() {
    let body = r#"{"id":"m","object":"chat.completion","created":42,"model":"magistral-medium-latest","choices":[{"index":0,"message":{"role":"assistant","content":[{"type":"thinking","thinking":[{"type":"text","text":"weighing it"}]},{"type":"text","text":"the answer"}]},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;
    let reply = decoded_reply("mistral/magistral-medium-latest", body);
    let message = &reply["choices"][0]["message"];
    assert_eq!(message["reasoning_content"], "weighing it");
    assert_eq!(message["content"], "the answer");
}

#[rstest]
#[case::reasoning_content(
    r#"{"role":"assistant","content":"done","reasoning_content":"why"}"#,
    "why",
    "done"
)]
#[case::reasoning_key(
    r#"{"role":"assistant","content":"done","reasoning":"why"}"#,
    "why",
    "done"
)]
#[case::think_block(
    r#"{"role":"assistant","content":"<think>why</think>done"}"#,
    "why",
    "done"
)]
fn xai_reasoning_content_reaches_the_client(
    #[case] message: &str,
    #[case] reasoning: &str,
    #[case] content: &str,
) {
    let body = format!(
        r#"{{"id":"x","object":"chat.completion","created":42,"model":"grok-3-mini","choices":[{{"index":0,"message":{message},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}}}"#
    );
    let reply = decoded_reply("xai/grok-3-mini", &body);
    let sent = &reply["choices"][0]["message"];
    assert_eq!(sent["reasoning_content"], reasoning);
    assert_eq!(sent["content"], content);
}
