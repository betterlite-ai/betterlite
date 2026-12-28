#![cfg(test)]

use super::{
    BaseTranslation as _, Data, GuardrailApiInputs, GuardrailContract, GuardrailFailure,
    GuardrailInputType, GuardrailLogTarget, GuardrailToApply, GuardrailValue, OcrHandler,
    TRANSLATIONS, TranslationCall,
};
use crate::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, GuardrailSkipFlags};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::routes::CallType;
use rstest::rstest;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

struct Record;
impl GuardrailContract for Record {
    fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        data: &mut Data,
        kind: GuardrailInputType,
        log: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        assert!(log.is_some());
        data.insert(
            "seen".to_owned(),
            serde_json::from_value(serde_json::json!([kind, inputs])).unwrap(),
        );
        inputs.texts = Some(vec!["changed".to_owned()]);
        ready(Ok(inputs))
    }
}
fn hook() -> GuardrailToApply<Record> {
    GuardrailToApply {
        guardrail: Arc::new(Record),
        guardrail_name: None,
        principal: serde_json::from_str(
            r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
        )
        .unwrap(),
        tool_calls: Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap()),
        skip_flags: GuardrailSkipFlags::default(),
        global_flags: GlobalSkipFlags::default(),
    }
}

#[rstest]
#[case::document(r#"{"type":"document_url","document_url":"doc"}"#, Some("doc"))]
#[case::image(r#"{"type":"image_url","image_url":"img"}"#, Some("img"))]
#[case::empty(r#"{"type":"image_url","image_url":""}"#, None)]
#[case::wrong(r#"{"type":"file","file":"url"}"#, None)]
#[case::absent("null", None)]
#[tokio::test]
async fn scans_only_references(#[case] source: &str, #[case] expected: Option<&str>) {
    let mut data: Data =
        serde_json::from_str(&format!(r#"{{"document":{source},"model":""}}"#)).unwrap();
    let before = data.clone();
    OcrHandler
        .process_input_messages(&mut data, &hook(), Some(&mut GuardrailLogTarget::default()))
        .await
        .unwrap();
    let seen = data.remove("seen");
    assert_eq!(data, before);
    let recorded = expected.map(|url| {
        GuardrailValue::Array(vec![
            GuardrailValue::Text("request".to_owned()),
            GuardrailValue::Object(BTreeMap::from([(
                "texts".to_owned(),
                GuardrailValue::Array(vec![GuardrailValue::Text(url.to_owned())]),
            )])),
        ])
    });
    assert_eq!(seen, recorded);
}

#[rstest]
#[case::absent("{}", r#"{"user_api_key_id":"test"}"#)]
#[case::null(r#"{"litellm_metadata":null}"#, "null")]
#[case::present(r#"{"litellm_metadata":{"id":"original"}}"#, r#"{"id":"original"}"#)]
#[tokio::test]
async fn replaces_only_scanned_pages(#[case] initial: &str, #[case] expected: &str) {
    assert_eq!(
        TRANSLATIONS.map(|(kind, _)| kind),
        [CallType::Ocr, CallType::Aocr]
    );
    let user = serde_json::from_str(r#"{"id":"test"}"#).unwrap();
    let mut data: Data = serde_json::from_str(initial).unwrap();
    let response: GuardrailValue = serde_json::from_str(
        r#"{"model":"scan","pages":[{"markdown":""},{"markdown":"a"},{"markdown":"b"}]}"#,
    )
    .unwrap();
    let mut log = GuardrailLogTarget::default();
    let call = TranslationCall {
        request_data: Some(&mut data),
        user_api_key_dict: Some(&user),
        logging_obj: Some(&mut log),
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: false,
    };
    let answer = OcrHandler
        .process_output_response(response, &hook(), call)
        .await
        .unwrap();
    assert_eq!(
        answer,
        serde_json::from_str(
            r#"{"model":"scan","pages":[{"markdown":""},{"markdown":"changed"},{"markdown":"b"}]}"#
        )
        .unwrap()
    );
    assert_eq!(
        data.remove("litellm_metadata").unwrap(),
        serde_json::from_str::<GuardrailValue>(expected).unwrap()
    );
    assert_eq!(
        data,
        serde_json::from_str(r#"{"seen":["response",{"model":"scan","texts":["a","b"]}]}"#)
            .unwrap()
    );
}

#[tokio::test]
async fn skips_blank_pages_and_user() {
    let mut data = Data::new();
    let mut log = GuardrailLogTarget::default();
    let call = TranslationCall {
        request_data: Some(&mut data),
        user_api_key_dict: None,
        logging_obj: Some(&mut log),
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: false,
    };
    let blank: GuardrailValue = serde_json::from_str(r#"{"pages":[{"markdown":""}]}"#).unwrap();
    assert_eq!(
        OcrHandler
            .process_output_response(blank.clone(), &hook(), call)
            .await
            .unwrap(),
        blank
    );
    assert!(data.is_empty());
}

use betterlite_config::loader::ConfigLoader;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_core::xai_mistral::NativeError;
use betterlite_core::xai_mistral::native::hooks::ocr;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use std::time::SystemTime;
use uuid::Uuid;

fn call_context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    })
}

#[rstest]
#[case::ocr(CallType::Ocr)]
#[case::aocr(CallType::Aocr)]
#[tokio::test]
async fn dispatch_selects_both_ocr_translations(#[case] kind: CallType) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: documents\n    litellm_params: {model: mistral/ocr}\n")
    .unwrap();
    let target = ChatDeployment::resolve(
        config.model_list.first().unwrap(),
        &OpenAiDefaults::default(),
    )
    .unwrap();
    let id = target.model_id.clone();
    let mut other = target.clone();
    other.litellm_model = "xai/up".to_owned();
    other.model_id = "other".to_owned();
    let dispatch = Dispatch::new(
        vec![target, other],
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    );
    let context = call_context();
    let handler = ocr::<OcrHandler, _, _>(&dispatch, "call", &id, kind, &context)
        .await
        .unwrap();
    let mut data: Data =
        serde_json::from_str(r#"{"document":{"type":"image_url","image_url":"img"}}"#).unwrap();
    handler
        .process_input_messages(&mut data, &hook(), Some(&mut GuardrailLogTarget::default()))
        .await
        .unwrap();
    assert!(data.contains_key("seen"));
    assert!(matches!(
        ocr::<OcrHandler, _, _>(&dispatch, "call", "other", kind, &context).await,
        Err(NativeError::Unsupported)
    ));
    assert!(matches!(
        ocr::<OcrHandler, _, _>(&dispatch, "call", &id, CallType::Completion, &context).await,
        Err(NativeError::Unsupported)
    ));
}
