use betterlite_prompts::arguments::json::Json as PromptJson;

use crate::api::messages_chat_call::ANTHROPIC_ADAPTER;
use crate::api::messages_chat_call::seams::InputTranslation as _;
use crate::api::messages_chat_transform::settings::AdapterSettings;

use super::{Declared, Unsupported, object};

#[tokio::test]
async fn adapter_translation_is_a_chat_request() {
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let mut predicates = Unsupported;
    let mut request = object(
        r#"{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"Hi"}],"max_tokens":32,"temperature":0.0}"#,
    );
    let (translated, mapping) = ANTHROPIC_ADAPTER
        .translate(&mut request, &settings, &mut predicates)
        .await
        .expect("the adapter translates")
        .expect("the adapter answers a request");
    assert_eq!(
        translated.get("model"),
        Some(&PromptJson::Text("openai/gpt-4o-mini".to_owned()))
    );
    assert!(translated.contains_key("messages"));
    assert!(mapping.is_empty());
}
