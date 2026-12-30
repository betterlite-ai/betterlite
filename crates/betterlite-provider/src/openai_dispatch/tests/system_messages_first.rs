use betterlite_models::controls::json_value::JsonValue;
use rstest::rstest;

use super::support;
use crate::openai_dispatch::call::ChatCall;
use crate::openai_dispatch::compose::chat_plan;
use crate::openai_dispatch::fixtures::answer::RecordedRequest;

// the reply, a developer turn, a user turn and a system turn, in the order the caller sent them
const SENT: &str = r#"{"model":"gpt-4o","messages":[{"role":"assistant","content":"a"},{"role":"developer","content":"d"},{"role":"user","content":"u"},{"role":"system","content":"s"}]}"#;

// The composed chat call takes litellm.openai_system_messages_first from its ChatCall, as the deployment path does.
#[rstest]
#[case::with_the_flag(true, ["d", "s", "a", "u"])]
#[case::without_the_flag(false, ["a", "d", "u", "s"])]
fn system_messages_first_orders_the_composed_chat(
    #[case] system_messages_first: bool,
    #[case] expected: [&str; 4],
) {
    let call = ChatCall {
        model: String::from("gpt-4o"),
        request: support::chat_request(SENT),
        credentials: support::credentials(Some("https://explicit.test/v1"), Some("sk-call"), None),
        headers: None,
        extra_headers: None,
        timeout: None,
        metadata: None,
        openai_system_messages_first: system_messages_first,
    };
    let plan = chat_plan(&support::composition(), &call).expect("the chat plan");
    let sent = RecordedRequest::of(&plan.prepared).expect("a prepared request");
    let fields = support::body_fields(&sent.body);
    let JsonValue::Array(messages) = support::field(&fields, "messages") else {
        panic!("the body's messages are a list");
    };
    let mut contents = Vec::new();
    for message in messages {
        let JsonValue::Object(message_fields) = message else {
            panic!("a message is an object");
        };
        contents.push(support::field(message_fields, "content").clone());
    }
    let expected_contents: Vec<JsonValue> = expected.into_iter().map(support::text_value).collect();
    assert_eq!(contents, expected_contents);
}
