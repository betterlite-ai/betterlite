use super::decode;
use betterlite_prompts::arguments::json::Json;
use uuid::Uuid;

#[test]
fn gpt_choice_fields() {
    let response = decode(br#"{"choices":[
        {"finish_reason":"max_tokens","provider_specific_fields":{"kept":true},"message":{"content":"<reasoning>x</reasoning>y"}},
        {"index":3,"message":{"tool_calls":[{"function":{"name":"f","arguments":"{}"}}]}}
    ]}"#).unwrap();
    let first = &response.choices[0];
    assert_eq!(first.index, Some(0));
    assert_eq!(first.finish_reason.as_deref(), Some("length"));
    let native = first.provider_specific_fields.as_ref().unwrap();
    assert_eq!(native["kept"], Json::Bool(true));
    assert_eq!(native["native_finish_reason"].as_str(), Some("max_tokens"));
    let other = &response.choices[1];
    assert_eq!(other.index, Some(3));
    assert_eq!(other.finish_reason.as_deref(), Some("tool_calls"));
    let message = other.message.as_ref().unwrap();
    assert_eq!(message.role.as_deref(), Some("assistant"));
    let Json::List(calls) = &message.metadata["tool_calls"] else {
        panic!("missing calls")
    };
    let tool = calls[0].as_object().unwrap();
    assert_eq!(tool["id"], Json::Text(Uuid::nil().to_string()));
    assert_eq!(tool["type"].as_str(), Some("function"));
}
