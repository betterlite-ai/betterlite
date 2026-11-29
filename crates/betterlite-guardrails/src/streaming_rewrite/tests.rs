#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::failure::UndeliverableStreamRewrite;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, NamedGuardrail, PostCallHook, PostCallSurface, UserApiKey,
};
use rstest::rstest;
use tracing::subscriber::set_default;

use super::callback::StepCallback;
use super::legacy::LegacyHookStreamAdapter;
use super::observer::{Records, StreamRewriteObserver};
use super::recorder::ScannedTextRecorder;
use super::step::{StepOutcome, StreamingStep, run_streaming_step};
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_translation::{BaseTranslation, GuardrailToApply, TranslationCall};

#[derive(Clone)]
enum Hook {
    Nothing,
    Replace(GuardrailValue),
    Mutate(GuardrailValue),
    Fail,
}

struct Scripted {
    texts: Option<Vec<String>>,
    tool_calls: Option<Vec<GuardrailValue>>,
}

struct Fake {
    name: Option<String>,
    texts_out: Option<Vec<String>>,
    tools_out: Option<Vec<GuardrailValue>>,
    apply_error: Option<GuardrailFailure>,
    surface: HookSurface,
    records_own: bool,
    covers: bool,
    hook: Hook,
    script: Mutex<VecDeque<Scripted>>,
}

const UNIFIED: HookSurface = HookSurface {
    apply: ApplySurface {
        own_apply_guardrail: true,
        use_native_lifecycle_hooks: false,
    },
    post_call: PostCallSurface {
        own_success_hook: false,
        own_streaming_iterator_hook: false,
    },
};

const LEGACY: HookSurface = HookSurface {
    apply: ApplySurface {
        own_apply_guardrail: false,
        use_native_lifecycle_hooks: false,
    },
    post_call: PostCallSurface {
        own_success_hook: true,
        own_streaming_iterator_hook: false,
    },
};

impl Fake {
    fn new(surface: HookSurface) -> Self {
        Self {
            name: Some("g".to_owned()),
            texts_out: None,
            tools_out: None,
            apply_error: None,
            surface,
            records_own: false,
            covers: false,
            hook: Hook::Nothing,
            script: Mutex::new(VecDeque::new()),
        }
    }
}

impl NamedGuardrail for Fake {
    fn guardrail_name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

impl GuardrailContract for Fake {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut RequestData,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        if let Some(error) = self.apply_error.clone() {
            return ready(Err(error));
        }
        let scripted = self
            .script
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        let Scripted { texts, tool_calls } = scripted.unwrap_or_else(|| Scripted {
            texts: self.texts_out.clone(),
            tool_calls: self.tools_out.clone(),
        });
        ready(Ok(with_rewrites(inputs, texts, tool_calls)))
    }

    fn messages_cover_full_request(&self) -> bool {
        self.covers
    }
}

impl StepCallback for Fake {
    fn hook_surface(&self) -> HookSurface {
        self.surface
    }

    fn records_own_information(&self) -> bool {
        self.records_own
    }

    fn async_post_call_success_hook(
        &self,
        call: PostCallHook<'_>,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        call.data.insert(
            "hook_user".to_owned(),
            GuardrailValue::Object(call.user_api_key_dict.clone()),
        );
        ready(match &self.hook {
            Hook::Nothing => Ok(None),
            Hook::Replace(value) => Ok(Some(value.clone())),
            Hook::Mutate(value) => {
                *call.response = Some(value.clone());
                Ok(None)
            }
            Hook::Fail => Err(GuardrailFailure::Other("hook exploded".to_owned())),
        })
    }
}

#[derive(Clone, Copy)]
enum Stored {
    Assembled,
    Nothing,
    Null,
}

struct Translation<const DELIVERS: bool> {
    tools: Option<Vec<GuardrailValue>>,
    stored: Stored,
    rescans: bool,
    omit_input_texts: bool,
}

impl<const DELIVERS: bool> Translation<DELIVERS> {
    fn new(tools: Option<Vec<GuardrailValue>>) -> Self {
        Self {
            tools,
            stored: Stored::Assembled,
            rescans: true,
            omit_input_texts: false,
        }
    }

    fn record_stream_facts(
        &self,
        request_data: &mut RequestData,
        responses_so_far: &[StreamItem],
    ) -> Vec<String> {
        let texts: Vec<String> = text_slot_texts(responses_so_far)
            .map(str::to_owned)
            .collect();
        request_data.insert("seen_kinds".to_owned(), item_kinds(responses_so_far));
        let text_refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let tools = self.tools.clone().unwrap_or_default();
        match self.stored {
            Stored::Assembled => {
                request_data.insert("response".to_owned(), assembled(&text_refs, &tools));
            }
            Stored::Null => {
                request_data.insert("response".to_owned(), GuardrailValue::Null);
            }
            Stored::Nothing => {}
        }
        texts
    }
}

fn texts_of(items: &[GuardrailValue]) -> Vec<String> {
    let mut texts = Vec::new();
    for item in items {
        if let GuardrailValue::Text(text) = item {
            texts.push(text.clone());
        }
    }
    texts
}

fn text_slot_texts(items: &[StreamItem]) -> impl Iterator<Item = &str> {
    items.iter().filter_map(|item| match item {
        StreamItem::Json(GuardrailValue::Text(text)) => Some(text.as_str()),
        StreamItem::Json(_) | StreamItem::Bytes(_) => None,
    })
}

fn apply_text_rewrite(items: &mut [StreamItem], rewritten: Option<Vec<String>>, text_count: usize) {
    let Some(matching_texts) = rewritten.filter(|texts| texts.len() == text_count) else {
        return;
    };
    let text_slots = items
        .iter_mut()
        .filter(|item| matches!(item, StreamItem::Json(GuardrailValue::Text(_))));
    for (item, text) in text_slots.zip(matching_texts) {
        *item = StreamItem::Json(GuardrailValue::Text(text));
    }
}

fn record_outputs(request_data: &mut RequestData, outputs: &GuardrailApiInputs) {
    let output_texts = outputs
        .texts
        .as_ref()
        .map_or(GuardrailValue::Null, |returned| {
            GuardrailValue::Array(returned.iter().cloned().map(GuardrailValue::Text).collect())
        });
    request_data.insert("output_texts".to_owned(), output_texts);
}

fn item_kinds(items: &[StreamItem]) -> GuardrailValue {
    let kinds = items
        .iter()
        .map(|item| match item {
            StreamItem::Json(_) => GuardrailValue::Text("json".to_owned()),
            StreamItem::Bytes(_) => GuardrailValue::Text("bytes".to_owned()),
        })
        .collect();
    GuardrailValue::Array(kinds)
}

fn assembled(texts: &[&str], tools: &[GuardrailValue]) -> GuardrailValue {
    let text_items = texts
        .iter()
        .map(|text| GuardrailValue::Text((*text).to_owned()))
        .collect();
    GuardrailValue::Object(BTreeMap::from([
        ("texts".to_owned(), GuardrailValue::Array(text_items)),
        (
            "tool_calls".to_owned(),
            GuardrailValue::Array(tools.to_vec()),
        ),
    ]))
}

fn stream_inputs(
    texts: Option<Vec<String>>,
    tool_calls: Option<Vec<GuardrailValue>>,
) -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts,
        images: None,
        tools: None,
        tool_calls,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    }
}

fn with_rewrites(
    mut inputs: GuardrailApiInputs,
    texts: Option<Vec<String>>,
    tool_calls: Option<Vec<GuardrailValue>>,
) -> GuardrailApiInputs {
    if let Some(updated_texts) = texts {
        inputs.texts = Some(updated_texts);
    }
    if let Some(updated_tool_calls) = tool_calls {
        inputs.tool_calls = Some(updated_tool_calls);
    }
    inputs
}

impl<const DELIVERS: bool> BaseTranslation for Translation<DELIVERS> {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    const DELIVERS_ENDED_STREAM_REWRITES: bool = DELIVERS;

    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(()))
    }

    async fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, Self::LogTarget>,
    ) -> Result<GuardrailValue, Self::Failure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let GuardrailValue::Object(fields) = response.clone() else {
            return Ok(response);
        };
        if !self.rescans {
            return Ok(response);
        }
        if let Some(data) = call.request_data {
            data.insert(
                "rescan_request_data".to_owned(),
                GuardrailValue::Boolean(true),
            );
        }
        let texts = match fields.get("texts") {
            Some(GuardrailValue::Array(items)) => Some(texts_of(items)),
            _ => None,
        };
        let tool_calls = match fields.get("tool_calls") {
            Some(GuardrailValue::Array(items)) => Some(items.clone()),
            _ => None,
        };
        let inputs = stream_inputs(texts, tool_calls);
        let mut request_data = RequestData::new();
        guardrail
            .apply_guardrail(
                inputs,
                &mut request_data,
                GuardrailInputType::Response,
                call.logging_obj,
            )
            .await?;
        Ok(response)
    }

    async fn process_streaming_response<G>(
        &self,
        responses_so_far: &mut Vec<StreamItem>,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, Self::LogTarget>,
    ) -> Result<(), Self::Failure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let request_data = call.request_data.unwrap();
        let logging_obj = call.logging_obj;
        request_data.insert(
            "rewrites_delivered".to_owned(),
            GuardrailValue::Boolean(call.deliver_ended_stream_rewrites),
        );
        request_data.insert(
            "scan_user_api_key".to_owned(),
            GuardrailValue::Boolean(call.user_api_key_dict.is_some()),
        );
        let texts = self.record_stream_facts(request_data, responses_so_far);
        let text_count = texts.len();
        let sent_texts = if self.omit_input_texts {
            None
        } else {
            Some(texts)
        };
        let inputs = stream_inputs(sent_texts, self.tools.clone());
        let outputs = guardrail
            .apply_guardrail(
                inputs,
                request_data,
                GuardrailInputType::Response,
                logging_obj,
            )
            .await?;
        record_outputs(request_data, &outputs);
        apply_text_rewrite(responses_so_far, outputs.texts, text_count);
        request_data.insert(
            "delivered_tools".to_owned(),
            GuardrailValue::Array(outputs.tool_calls.unwrap_or_default()),
        );
        Ok(())
    }
}

// Writes a text rewrite into the stream and then fails, so only the step's release puts the originals back
struct FailingTranslation;

impl BaseTranslation for FailingTranslation {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    const DELIVERS_ENDED_STREAM_REWRITES: bool = true;

    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(()))
    }

    fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, Self::LogTarget>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(response))
    }

    fn process_streaming_response<G>(
        &self,
        responses_so_far: &mut Vec<StreamItem>,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        apply_text_rewrite(responses_so_far, Some(vec!["written".to_owned()]), 1);
        ready(Err(GuardrailFailure::Undeliverable(
            UndeliverableStreamRewrite {
                guardrail_name: "g".to_owned(),
                reason: "the stream could not carry the rewrite".to_owned(),
            },
        )))
    }
}

fn tool(name: &str, arguments: &str) -> GuardrailValue {
    let function = BTreeMap::from([
        ("name".to_owned(), GuardrailValue::Text(name.to_owned())),
        (
            "arguments".to_owned(),
            GuardrailValue::Text(arguments.to_owned()),
        ),
    ]);
    GuardrailValue::Object(BTreeMap::from([(
        "function".to_owned(),
        GuardrailValue::Object(function),
    )]))
}

fn chunks(texts: &[&str]) -> Vec<StreamItem> {
    texts
        .iter()
        .map(|text| StreamItem::Json(GuardrailValue::Text((*text).to_owned())))
        .collect()
}

fn record_applied(request_data: &mut RequestData, guardrail_name: &str) {
    let entry = request_data
        .entry("applied".to_owned())
        .or_insert_with(|| GuardrailValue::Array(Vec::new()));
    if let GuardrailValue::Array(names) = entry {
        names.push(GuardrailValue::Text(guardrail_name.to_owned()));
    }
}

fn principal() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#)
        .unwrap()
}

struct Run {
    outcome: Result<StepOutcome, GuardrailFailure>,
    chunks: Vec<StreamItem>,
    hook_input: RequestData,
}

async fn run<const DELIVERS: bool>(
    fake: &Fake,
    translation: &Translation<DELIVERS>,
    texts: &[&str],
) -> Run {
    let streaming_chunks = chunks(texts);
    Box::pin(run_items(fake, translation, streaming_chunks)).await
}

async fn run_items<T>(fake: &Fake, translation: &T, mut streaming_chunks: Vec<StreamItem>) -> Run
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let mut hook_input = RequestData::from([(
        "response".to_owned(),
        GuardrailValue::Text("stale".to_owned()),
    )]);
    let user = UserApiKey::from([("user".to_owned(), GuardrailValue::Text("u".to_owned()))]);
    let caller = principal();
    let step = StreamingStep {
        guardrail: "g",
        streaming_chunks: &mut streaming_chunks,
        hook_input: &mut hook_input,
        user_api_key_dict: &user,
        principal: &caller,
        logging_obj: None::<&mut GuardrailLogTarget>,
    };
    let outcome = Box::pin(run_streaming_step(fake, translation, step, record_applied)).await;
    Run {
        outcome,
        chunks: streaming_chunks,
        hook_input,
    }
}

fn applied_names(hook_input: &RequestData) -> Option<&GuardrailValue> {
    hook_input.get("applied")
}

fn only_applied() -> GuardrailValue {
    GuardrailValue::Array(vec![GuardrailValue::Text("g".to_owned())])
}

const NO_WRITE_BACK: &str =
    "this endpoint's streaming pipeline does not write ended-stream rewrites back yet";
const COUNT_CHANGE: &str = "the guardrail returned 2 tool calls for a stream that carried 1, and a rewrite that drops or adds a tool call cannot be written back";

#[derive(Clone, Copy)]
enum Expect {
    Applied { rewritten: bool },
    Discarded(&'static str),
}

#[rstest]
#[case::text_rewrite(Some(&["A", "B"][..]), None, false, Expect::Applied { rewritten: true })]
#[case::no_rewrite(None, None, false, Expect::Applied { rewritten: false })]
#[case::same_text_is_no_rewrite(Some(&["a", "b"][..]), None, false, Expect::Applied { rewritten: false })]
#[case::tool_rewrite(None, Some(vec![tool("f", "{\"x\":2}")]), false, Expect::Applied { rewritten: false })]
#[case::tool_added(None, Some(vec![tool("f", "{}"), tool("g", "{}")]), false, Expect::Discarded(COUNT_CHANGE))]
#[case::count_change_discards_text_too(Some(&["A", "B"][..]), Some(vec![tool("f", "{}"), tool("g", "{}")]), false, Expect::Discarded(COUNT_CHANGE))]
#[case::own_information(Some(&["A", "B"][..]), None, true, Expect::Applied { rewritten: true })]
#[tokio::test]
async fn streaming_rewrite_delivers(
    #[case] texts_out: Option<&[&str]>,
    #[case] tools_out: Option<Vec<GuardrailValue>>,
    #[case] records_own: bool,
    #[case] expect: Expect,
) {
    let mut fake = Fake::new(UNIFIED);
    fake.texts_out = texts_out.map(|items| items.iter().map(|item| (*item).to_owned()).collect());
    fake.tools_out.clone_from(&tools_out);
    fake.records_own = records_own;
    let translation = Translation::<true>::new(Some(vec![tool("f", "{}")]));
    let result = Box::pin(run(&fake, &translation, &["a", "b"])).await;
    assert_eq!(
        result.hook_input.get("rewrites_delivered"),
        Some(&GuardrailValue::Boolean(true))
    );
    assert_eq!(
        result.hook_input.get("scan_user_api_key"),
        Some(&GuardrailValue::Boolean(true))
    );
    match expect {
        Expect::Applied { rewritten } => {
            assert_eq!(result.outcome, Ok(StepOutcome::Applied));
            let expected_chunks = if rewritten {
                chunks(&["A", "B"])
            } else {
                chunks(&["a", "b"])
            };
            assert_eq!(result.chunks, expected_chunks);
            let expected_names = only_applied();
            let expected = (!records_own).then_some(&expected_names);
            assert_eq!(applied_names(&result.hook_input), expected);
            let delivered = tools_out.unwrap_or_else(|| vec![tool("f", "{}")]);
            assert_eq!(
                result.hook_input.get("delivered_tools"),
                Some(&GuardrailValue::Array(delivered))
            );
        }
        Expect::Discarded(reason) => {
            let outcome = StepOutcome::Discarded {
                reason: reason.to_owned(),
            };
            assert_eq!(result.outcome, Ok(outcome));
            assert_eq!(result.chunks, chunks(&["a", "b"]));
            assert_eq!(applied_names(&result.hook_input), None);
        }
    }
}

#[rstest]
#[case::text_rewrite(Some(&["A", "B"][..]), None, Expect::Discarded(NO_WRITE_BACK))]
#[case::tool_rewrite(None, Some(vec![tool("f", "{\"x\":2}")]), Expect::Discarded(NO_WRITE_BACK))]
#[case::no_rewrite(None, None, Expect::Applied { rewritten: false })]
#[case::count_change_first(Some(&["A", "B"][..]), Some(vec![tool("f", "{}"), tool("g", "{}")]), Expect::Discarded(COUNT_CHANGE))]
#[tokio::test]
async fn streaming_rewrite_no_write_back(
    #[case] texts_out: Option<&[&str]>,
    #[case] tools_out: Option<Vec<GuardrailValue>>,
    #[case] expect: Expect,
) {
    let mut fake = Fake::new(UNIFIED);
    fake.texts_out = texts_out.map(|items| items.iter().map(|item| (*item).to_owned()).collect());
    fake.tools_out = tools_out;
    let translation = Translation::<false>::new(Some(vec![tool("f", "{}")]));
    let result = Box::pin(run(&fake, &translation, &["a", "b"])).await;
    assert_eq!(result.chunks, chunks(&["a", "b"]));
    assert_eq!(
        result.hook_input.get("rewrites_delivered"),
        Some(&GuardrailValue::Boolean(false))
    );
    match expect {
        Expect::Applied { .. } => {
            assert_eq!(result.outcome, Ok(StepOutcome::Applied));
            assert_eq!(applied_names(&result.hook_input), Some(&only_applied()));
        }
        Expect::Discarded(reason) => {
            let outcome = StepOutcome::Discarded {
                reason: reason.to_owned(),
            };
            assert_eq!(result.outcome, Ok(outcome));
            assert_eq!(applied_names(&result.hook_input), None);
        }
    }
}

#[rstest]
#[case::undeliverable_error(
    GuardrailFailure::Undeliverable(UndeliverableStreamRewrite { guardrail_name: "g".to_owned(), reason: "nope".to_owned() }),
    Ok(StepOutcome::Discarded { reason: "nope".to_owned() })
)]
#[case::other_error(GuardrailFailure::Other("hook exploded".to_owned()), Err(GuardrailFailure::Other("hook exploded".to_owned())))]
#[tokio::test]
async fn streaming_rewrite_errors(
    #[case] error: GuardrailFailure,
    #[case] expected: Result<StepOutcome, GuardrailFailure>,
) {
    let mut fake = Fake::new(UNIFIED);
    fake.apply_error = Some(error);
    let translation = Translation::<true>::new(None);
    let result = Box::pin(run(&fake, &translation, &["a"])).await;
    assert_eq!(result.outcome, expected);
    assert_eq!(result.chunks, chunks(&["a"]));
    assert_eq!(applied_names(&result.hook_input), None);
}

#[tokio::test]
async fn streaming_rewrite_releases_originals_after_a_partial_write() {
    let fake = Fake::new(UNIFIED);
    let translation = FailingTranslation;
    let result = Box::pin(run_items(&fake, &translation, chunks(&["a"]))).await;
    let outcome = StepOutcome::Discarded {
        reason: "the stream could not carry the rewrite".to_owned(),
    };
    assert_eq!(result.outcome, Ok(outcome));
    assert_eq!(result.chunks, chunks(&["a"]));
}

#[tokio::test]
async fn bytes_item_reaches_the_translation_in_place() {
    let mut fake = Fake::new(UNIFIED);
    fake.texts_out = Some(vec!["A".to_owned(), "B".to_owned()]);
    let translation = Translation::<true>::new(None);
    let raw = b"data: {\"delta\":\"x\"}".to_vec();
    let items = vec![
        StreamItem::Json(GuardrailValue::Text("a".to_owned())),
        StreamItem::Bytes(raw.clone()),
        StreamItem::Json(GuardrailValue::Text("b".to_owned())),
    ];
    let result = Box::pin(run_items(&fake, &translation, items.clone())).await;
    assert_eq!(result.outcome, Ok(StepOutcome::Applied));
    assert_eq!(
        result.hook_input.get("seen_kinds"),
        Some(&item_kinds(&items))
    );
    let rewritten = vec![
        StreamItem::Json(GuardrailValue::Text("A".to_owned())),
        StreamItem::Bytes(raw),
        StreamItem::Json(GuardrailValue::Text("B".to_owned())),
    ];
    assert_eq!(result.chunks, rewritten);
}

#[tokio::test]
async fn bytes_item_survives_a_discarded_rewrite() {
    let mut fake = Fake::new(UNIFIED);
    fake.texts_out = Some(vec!["A".to_owned()]);
    let translation = Translation::<false>::new(None);
    let items = vec![
        StreamItem::Json(GuardrailValue::Text("a".to_owned())),
        StreamItem::Bytes(b"data: raw".to_vec()),
    ];
    let result = Box::pin(run_items(&fake, &translation, items.clone())).await;
    let outcome = StepOutcome::Discarded {
        reason: NO_WRITE_BACK.to_owned(),
    };
    assert_eq!(result.outcome, Ok(outcome));
    assert_eq!(result.chunks, items);
}

#[tokio::test]
async fn streaming_rewrite_drops_stale_response() {
    let fake = Fake::new(UNIFIED);
    let mut translation = Translation::<true>::new(None);
    translation.stored = Stored::Nothing;
    let result = Box::pin(run(&fake, &translation, &["a"])).await;
    assert_eq!(result.hook_input.get("response"), None);
}

#[rstest]
#[case::replace_texts(Hook::Replace(assembled(&["A", "B"], &[tool("f", "{}")])), Stored::Assembled, true, Expect::Applied { rewritten: true })]
#[case::mutate_in_place(Hook::Mutate(assembled(&["A", "B"], &[tool("f", "{}")])), Stored::Assembled, true, Expect::Applied { rewritten: true })]
#[case::untouched(Hook::Nothing, Stored::Assembled, true, Expect::Applied { rewritten: false })]
#[case::no_stored_response(Hook::Nothing, Stored::Nothing, true, Expect::Applied { rewritten: false })]
#[case::null_response_is_absent(Hook::Nothing, Stored::Null, true, Expect::Applied { rewritten: false })]
#[case::fewer_texts(Hook::Replace(assembled(&["A"], &[tool("f", "{}")])), Stored::Assembled, true, Expect::Discarded("the legacy hook returned 1 texts for a stream that carried 2"))]
#[case::tool_changed(Hook::Replace(assembled(&["a", "b"], &[tool("f", "{\"x\":2}")])), Stored::Assembled, true, Expect::Discarded("the legacy hook changed a tool call's name or arguments, which this path cannot write back"))]
#[case::tool_dropped(Hook::Replace(assembled(&["a", "b"], &[])), Stored::Assembled, true, Expect::Discarded("the legacy hook returned 0 tool calls for a stream that carried 1"))]
#[case::not_rescannable(
    Hook::Nothing,
    Stored::Assembled,
    false,
    Expect::Discarded(
        "the legacy hook's response could not be rescanned by this endpoint's translation"
    )
)]
#[tokio::test]
async fn streaming_rewrite_legacy_hook(
    #[case] hook: Hook,
    #[case] stored: Stored,
    #[case] rescans: bool,
    #[case] expect: Expect,
) {
    let mut fake = Fake::new(LEGACY);
    fake.hook = hook;
    let mut translation = Translation::<true>::new(Some(vec![tool("f", "{}")]));
    translation.stored = stored;
    translation.rescans = rescans;
    let result = Box::pin(run(&fake, &translation, &["a", "b"])).await;
    let user = GuardrailValue::Object(BTreeMap::from([(
        "user".to_owned(),
        GuardrailValue::Text("u".to_owned()),
    )]));
    assert_eq!(result.hook_input.get("hook_user"), Some(&user));
    assert_eq!(result.hook_input.get("rescan_request_data"), None);
    match expect {
        Expect::Applied { rewritten } => {
            assert_eq!(result.outcome, Ok(StepOutcome::Applied));
            let expected = if rewritten {
                chunks(&["A", "B"])
            } else {
                chunks(&["a", "b"])
            };
            assert_eq!(result.chunks, expected);
            assert_eq!(applied_names(&result.hook_input), Some(&only_applied()));
        }
        Expect::Discarded(reason) => {
            let outcome = StepOutcome::Discarded {
                reason: reason.to_owned(),
            };
            assert_eq!(result.outcome, Ok(outcome));
            assert_eq!(result.chunks, chunks(&["a", "b"]));
            assert_eq!(applied_names(&result.hook_input), None);
        }
    }
}

#[tokio::test]
async fn streaming_rewrite_legacy_keeps_absent_texts() {
    let fake = Fake::new(LEGACY);
    let mut translation = Translation::<true>::new(Some(vec![tool("f", "{}")]));
    translation.omit_input_texts = true;
    let result = Box::pin(run(&fake, &translation, &[])).await;
    assert_eq!(result.outcome, Ok(StepOutcome::Applied));
    assert_eq!(
        result.hook_input.get("output_texts"),
        Some(&GuardrailValue::Null)
    );
}

#[tokio::test]
async fn streaming_rewrite_legacy_tool_only() {
    let fake = Fake::new(LEGACY);
    let translation = Translation::<true>::new(Some(vec![tool("f", "{}")]));
    let result = Box::pin(run(&fake, &translation, &[])).await;
    assert_eq!(result.outcome, Ok(StepOutcome::Applied));
    assert_eq!(applied_names(&result.hook_input), Some(&only_applied()));
}

#[tokio::test]
async fn streaming_rewrite_legacy_hook_error() {
    let mut fake = Fake::new(LEGACY);
    fake.hook = Hook::Fail;
    let translation = Translation::<true>::new(None);
    let result = Box::pin(run(&fake, &translation, &["a"])).await;
    assert_eq!(
        result.outcome,
        Err(GuardrailFailure::Other("hook exploded".to_owned()))
    );
    assert_eq!(result.chunks, chunks(&["a"]));
}

#[rstest]
#[case::named(Some("g"), "g")]
#[case::unnamed(None, "unknown")]
#[tokio::test]
async fn streaming_rewrite_adapter_error(#[case] name: Option<&str>, #[case] expected: &str) {
    let mut fake = Fake::new(LEGACY);
    fake.name = name.map(str::to_owned);
    let mut rescan_less = Translation::<true>::new(None);
    rescan_less.rescans = false;
    let user = UserApiKey::new();
    let caller = principal();
    let adapter = LegacyHookStreamAdapter {
        inner: &fake,
        endpoint_translation: &rescan_less,
        user_api_key_dict: &user,
        principal: &caller,
    };
    let mut request_data = RequestData::from([("response".to_owned(), assembled(&["a"], &[]))]);
    let inputs = stream_inputs(Some(vec!["a".to_owned()]), None);
    let result = adapter
        .apply_guardrail(
            inputs,
            &mut request_data,
            GuardrailInputType::Response,
            None,
        )
        .await;
    let Err(GuardrailFailure::Undeliverable(undeliverable)) = result else {
        panic!("expected an undeliverable rewrite");
    };
    assert_eq!(undeliverable.guardrail_name, expected);
}

#[test]
fn streaming_rewrite_adapter_cover_flags() {
    let translation = Translation::<true>::new(None);
    let user = UserApiKey::new();
    let caller = principal();
    let mut covering = Fake::new(LEGACY);
    covering.covers = true;
    let covering_adapter = LegacyHookStreamAdapter {
        inner: &covering,
        endpoint_translation: &translation,
        user_api_key_dict: &user,
        principal: &caller,
    };
    assert!(covering_adapter.messages_cover_full_request());
    let hiding = Fake::new(LEGACY);
    let hiding_adapter = LegacyHookStreamAdapter {
        inner: &hiding,
        endpoint_translation: &translation,
        user_api_key_dict: &user,
        principal: &caller,
    };
    assert!(!hiding_adapter.messages_cover_full_request());
}

#[test]
fn streaming_rewrite_recorder_names_itself() {
    let recorder = ScannedTextRecorder {
        guardrail_name: "g".to_owned(),
        inputs: Mutex::new(None),
    };
    assert_eq!(recorder.guardrail_name(), Some("g"));
}

#[test]
fn streaming_rewrite_observer_cover_flags() {
    let quiet = Fake::new(UNIFIED);
    let observer = StreamRewriteObserver {
        inner: &quiet,
        records: Mutex::new(Records::default()),
    };
    assert!(!observer.messages_cover_full_request());
}

#[tokio::test]
async fn streaming_rewrite_observer_sticks() {
    let mut fake = Fake::new(UNIFIED);
    fake.covers = true;
    fake.script = Mutex::new(VecDeque::from([
        Scripted {
            texts: Some(vec!["b".to_owned()]),
            tool_calls: Some(vec![tool("f", "{}"), tool("f", "{}")]),
        },
        Scripted {
            texts: None,
            tool_calls: Some(vec![tool("f", "{}")]),
        },
    ]));
    let observer = StreamRewriteObserver {
        inner: &fake,
        records: Mutex::new(Records::default()),
    };
    assert_eq!(observer.guardrail_name(), Some("g"));
    assert!(observer.messages_cover_full_request());
    let mut request_data = RequestData::new();
    let sent = stream_inputs(Some(vec!["a".to_owned()]), Some(vec![tool("f", "{}")]));
    observer
        .apply_guardrail(
            sent.clone(),
            &mut request_data,
            GuardrailInputType::Response,
            None,
        )
        .await
        .unwrap();
    observer
        .apply_guardrail(sent, &mut request_data, GuardrailInputType::Response, None)
        .await
        .unwrap();
    let records = observer.records.lock().unwrap();
    assert!(records.rewrote_texts);
    assert!(records.rewrote_tool_calls);
    assert_eq!(records.tool_call_count_change, Some((1, 2)));
}

#[rstest]
#[case::unified([true, false, false, false], [true, true])]
#[case::native_hooks_only([true, true, false, false], [false, false])]
#[case::native_with_post_call([true, true, true, false], [false, true])]
#[case::post_call_only([false, false, true, false], [false, true])]
#[case::post_call_and_iterator([false, false, true, true], [false, false])]
#[case::iterator_only([false, false, false, true], [false, false])]
#[case::neither([false, false, false, false], [false, false])]
fn streaming_rewrite_capabilities(#[case] flags: [bool; 4], #[case] expected: [bool; 2]) {
    let [own_apply, native, success, iterator] = flags;
    let fake = Fake::new(HookSurface {
        apply: ApplySurface {
            own_apply_guardrail: own_apply,
            use_native_lifecycle_hooks: native,
        },
        post_call: PostCallSurface {
            own_success_hook: success,
            own_streaming_iterator_hook: iterator,
        },
    });
    let actual = [
        StepCallback::supports_unified_execution(&fake),
        StepCallback::supports_streaming_execution(&fake),
    ];
    assert_eq!(actual, expected);
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn streaming_rewrite_logs_discard() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    let mut fake = Fake::new(UNIFIED);
    fake.texts_out = Some(vec!["A".to_owned()]);
    let translation = Translation::<false>::new(None);
    Box::pin(run(&fake, &translation, &["a"])).await;
    drop(guard);
    let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("WARN"), "{logged}");
    assert!(logged.contains("guardrail=\"g\""), "{logged}");
    assert!(logged.contains(NO_WRITE_BACK), "{logged}");
}
