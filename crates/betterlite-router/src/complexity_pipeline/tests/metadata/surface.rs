use betterlite_core::routes::CallType;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use betterlite_prompts::response_tool_calls::structured::{
    MappedHandler, RouteCallTypes, StructuredMessageHandler,
};
use rand::SeedableRng as _;
use rstest::rstest;

use super::{Json, JsonMap, StdRng, messages, setup};
use crate::complexity_pipeline::Translations;
use crate::complexity_pipeline::fixtures::scenario::Mode;

struct Input(&'static str);

impl StructuredMessageHandler for Input {
    fn get_structured_messages(&self, request_kwargs: &Object) -> Option<Vec<Message>> {
        Some(messages(request_kwargs.get(self.0)?.as_str()?))
    }
}

pub(super) struct Routes;
impl RouteCallTypes<CallType> for Routes {
    fn call_types_for_route(&self, route: &str) -> Option<Vec<CallType>> {
        (route == "/v1/responses").then(|| vec![CallType::Responses])
    }
}

impl Translations for Routes {
    fn mappings(&self) -> Vec<MappedHandler<'_, CallType>> {
        vec![
            MappedHandler {
                call_types: &[CallType::Completion],
                handler: &Input("other"),
            },
            MappedHandler {
                call_types: &[CallType::Responses],
                handler: &Input("input"),
            },
        ]
    }
}

#[rstest]
#[case::matched(r#"{"litellm_metadata":{"user_api_key_request_route":"/v1/responses"},"other":"force LITELLM ESCALATE","input":"hello"}"#)]
#[case::unknown(
    r#"{"litellm_metadata":{"user_api_key_request_route":"/unknown"},"input":"hello"}"#
)]
#[case::missing(r#"{"input":"hello"}"#)]
#[tokio::test]
async fn complexity_pipeline_behaviors(#[case] raw: &str) {
    let mut scene = setup();
    scene.translations = Some(&Routes);
    let mut kwargs: JsonMap = serde_json::from_str(raw).unwrap();
    let result = scene
        .run(&[], None, &mut kwargs, &mut StdRng::seed_from_u64(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.response.model, "fast");
    assert_eq!(result.response.messages, None);
    scene.mode = Mode::Filtered;
    scene.default_model = Some("blocked".to_owned());
    let custom = scene
        .run(&[], None, &mut kwargs, &mut StdRng::seed_from_u64(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(custom.response.model, "base");
    let captured = scene.classification.lock().unwrap();
    let context = captured.as_ref().unwrap();
    assert!(context.raw_messages.is_empty());
    assert_eq!(
        context.structured_messages.first().unwrap()["content"],
        Json::Text("hello".to_owned())
    );
}
