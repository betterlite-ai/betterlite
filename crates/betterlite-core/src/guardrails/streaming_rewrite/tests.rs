#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use rstest::rstest;

use super::capability::find_guardrail_callback;
use super::failure::UndeliverableStreamRewrite;
use super::shapes::{ToolShape, count_change, tool_call_mismatch_reason, tool_call_shape};
use super::traits::{CallbackEntry, NamedGuardrail};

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

#[test]
fn streaming_rewrite_undeliverable_message() {
    let undeliverable = UndeliverableStreamRewrite {
        guardrail_name: "pii".to_owned(),
        reason: "because".to_owned(),
    };
    assert_eq!(
        undeliverable.to_string(),
        "Guardrail 'pii' rewrote the streamed response but the rewrite cannot be written back to the stream: because"
    );
}

#[derive(Clone, Copy)]
enum Entry {
    Guardrail(&'static str),
    Unnamed,
    Other,
}

struct Named(Option<&'static str>);

impl NamedGuardrail for Named {
    fn guardrail_name(&self) -> Option<&str> {
        self.0
    }
}

struct Registered(Entry, Named);

impl CallbackEntry for Registered {
    type Guardrail = Named;

    fn as_guardrail(&self) -> Option<&Named> {
        match self.0 {
            Entry::Other => None,
            Entry::Guardrail(_) | Entry::Unnamed => Some(&self.1),
        }
    }
}

fn registered(entry: Entry) -> Registered {
    let name = match entry {
        Entry::Guardrail(name) => Some(name),
        Entry::Unnamed | Entry::Other => None,
    };
    Registered(entry, Named(name))
}

#[rstest]
#[case::found(&[Entry::Other, Entry::Guardrail("a"), Entry::Guardrail("b")], "b", true)]
#[case::missing(&[Entry::Guardrail("a")], "b", false)]
#[case::unnamed_never_matches(&[Entry::Unnamed], "", false)]
#[case::empty(&[], "a", false)]
fn streaming_rewrite_find_callback(
    #[case] entries: &[Entry],
    #[case] wanted: &str,
    #[case] found: bool,
) {
    let callbacks: Vec<Registered> = entries.iter().map(|entry| registered(*entry)).collect();
    let result = find_guardrail_callback(wanted, &callbacks);
    assert_eq!(result.is_some(), found);
    assert_eq!(
        result.and_then(NamedGuardrail::guardrail_name),
        found.then_some(wanted)
    );
}

#[rstest]
#[case::not_an_object(GuardrailValue::Text("x".to_owned()), ToolShape::default())]
#[case::no_function(GuardrailValue::Object(BTreeMap::new()), ToolShape::default())]
#[case::function_not_object(
    GuardrailValue::Object(BTreeMap::from([("function".to_owned(), GuardrailValue::Null)])),
    ToolShape::default()
)]
#[case::complete(
    tool("f", "{}"),
    ToolShape { name: Some(GuardrailValue::Text("f".to_owned())), arguments: Some(GuardrailValue::Text("{}".to_owned())) }
)]
#[case::null_name_is_absent(
    GuardrailValue::Object(BTreeMap::from([("function".to_owned(), GuardrailValue::Object(BTreeMap::from([
        ("name".to_owned(), GuardrailValue::Null),
        ("arguments".to_owned(), GuardrailValue::Null),
    ])))])),
    ToolShape::default()
)]
fn streaming_rewrite_tool_shape(#[case] tool_call: GuardrailValue, #[case] expected: ToolShape) {
    assert_eq!(tool_call_shape(&tool_call), expected);
}

#[rstest]
#[case::equal(Some(&["a"][..]), Some(&["a"][..]), None)]
#[case::none_equals_none(None, None, None)]
#[case::none_differs_from_empty(None, Some(&[][..]), Some((0, 0)))]
#[case::same_count(Some(&["a"][..]), Some(&["b"][..]), Some((1, 1)))]
#[case::different_count(Some(&["a"][..]), Some(&["a", "b"][..]), Some((1, 2)))]
fn streaming_rewrite_mismatch(
    #[case] sent: Option<&[&str]>,
    #[case] returned: Option<&[&str]>,
    #[case] counts: Option<(usize, usize)>,
) {
    let shape = |value: &&str| ToolShape {
        name: Some(GuardrailValue::Text((*value).to_owned())),
        arguments: None,
    };
    let sent_shapes: Option<Vec<ToolShape>> = sent.map(|items| items.iter().map(shape).collect());
    let returned_shapes: Option<Vec<ToolShape>> =
        returned.map(|items| items.iter().map(shape).collect());
    let reason = tool_call_mismatch_reason(sent_shapes.as_deref(), returned_shapes.as_deref());
    let expected = counts.map(|(sent_count, returned_count)| {
        if sent_count == returned_count {
            "the legacy hook changed a tool call's name or arguments, which this path cannot write back".to_owned()
        } else {
            format!("the legacy hook returned {returned_count} tool calls for a stream that carried {sent_count}")
        }
    });
    assert_eq!(reason, expected);
    let changed = count_change(sent_shapes.as_deref(), returned_shapes.as_deref());
    let expected_change =
        counts.filter(|(sent_count, returned_count)| sent_count != returned_count);
    assert_eq!(changed, expected_change);
}
