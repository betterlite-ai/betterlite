#![cfg(test)]

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};
use tracing::Level;
use tracing::subscriber::set_default;

use betterlite_openai::openai_base_config::Object;
use rstest::rstest;

use super::tests::{callback, catalog, markers};
use super::{Context, active_compression, arm_pre_call};

const MODEL: &str = r#"{"model":"auto_router/x","auto_router_model_compression":"model","auto_router_routing_compression":"route"}"#;
const OFF: &str = r#"{"model":"auto_router/x","auto_router_model_compression":"none"}"#;
const UNKNOWN: &str = r#"{"model":"auto_router/x","auto_router_model_compression":"mask"}"#;

fn active() -> BTreeSet<String> {
    active_compression(&[
        callback(Some("model"), "headroom"),
        callback(Some("route"), "typesafe"),
        callback(Some("other"), "compresr"),
        callback(Some("mask"), "lakera"),
    ])
}

fn data(text: &str) -> Object {
    serde_json::from_str(text).unwrap()
}

#[rstest]
#[case::create(
    r#"{"model":"alias"}"#,
    r#"{"model":"alias","metadata":{"guardrails":["model"]}}"#
)]
#[case::replace(
    r#"{"model":"group","metadata":{"guardrails":"wrong"}}"#,
    r#"{"model":"group","metadata":{"guardrails":["model"]}}"#
)]
#[case::append(
    r#"{"model":"alias","metadata":{"guardrails":["mask","mask"],"tag":"keep"}}"#,
    r#"{"model":"alias","metadata":{"guardrails":["mask","mask","model"],"tag":"keep"}}"#
)]
#[case::existing(
    r#"{"model":"alias","metadata":{"guardrails":["model","mask"]}}"#,
    r#"{"model":"alias","metadata":{"guardrails":["model","mask"]}}"#
)]
#[case::internal(
    r#"{"model":"group","metadata":{"other":true},"litellm_metadata":{}}"#,
    r#"{"model":"group","metadata":{"other":true},"litellm_metadata":{"guardrails":["model"]}}"#
)]
#[case::null_internal(
    r#"{"model":"alias","metadata":{"keep":"value"},"litellm_metadata":null}"#,
    r#"{"model":"alias","metadata":{"keep":"value"},"litellm_metadata":{"guardrails":["model"]}}"#
)]
#[case::malformed(
    r#"{"model":"alias","metadata":"wrong"}"#,
    r#"{"model":"alias","metadata":{"guardrails":["model"]}}"#
)]
fn arms_only_the_active_model(#[case] input: &str, #[case] expected: &str) {
    let rows = catalog(&[MODEL]);
    let mut context = Context::default();
    let mut request = data(input);
    arm_pre_call(&mut context, Some(&markers(&rows)), &mut request, active()).unwrap();
    assert!(context.model_hop_armed);
    assert_eq!(
        context.suppressed_guardrails,
        BTreeSet::from(["route".to_owned(), "other".to_owned()])
    );
    assert_eq!(request, data(expected));
}

#[rstest]
#[case::off(OFF)]
#[case::inactive(UNKNOWN)]
#[case::route_only(r#"{"model":"auto_router/x","auto_router_routing_compression":"route"}"#)]
fn suppresses_all(#[case] row: &str) {
    let rows = catalog(&[row]);
    let mut context = Context::default();
    let input = r#"{"model":"alias","metadata":{"suppressed_guardrails":["mask"]}}"#;
    let mut request = data(input);
    arm_pre_call(&mut context, Some(&markers(&rows)), &mut request, active()).unwrap();
    assert_eq!(request, data(input));
    assert_eq!(context.suppressed_guardrails, active());
    assert!(!context.model_hop_armed);
}

#[rstest]
#[case::absent("{}")]
#[case::null(r#"{"model":null}"#)]
#[case::empty(r#"{"model":""}"#)]
#[case::no_policy(r#"{"model":"plain"}"#)]
#[case::no_router(r#"{"model":"alias"}"#)]
fn resets_before_early_returns(#[case] wire: &str) {
    let rows = catalog(&[MODEL]);
    let source = markers(&rows);
    let mut context = Context::default();
    let mut request = data(wire);
    let router = (wire != r#"{"model":"alias"}"#).then_some(&source);
    arm_pre_call(
        &mut context,
        Some(&source),
        &mut data(r#"{"model":"alias"}"#),
        active(),
    )
    .unwrap();
    assert!(context.model_hop_armed);
    arm_pre_call(&mut context, router, &mut request, active()).unwrap();
    assert_eq!(request, data(wire));
    assert_eq!(context, Context::default());
}

#[test]
fn uses_nested_tags() {
    let rows = catalog(&[
        OFF,
        r#"{"model":"auto_router/x","auto_router_model_compression":"model","tags":["red"]}"#,
    ]);
    let mut request = data(r#"{"model":"alias","litellm_params":{"metadata":{"tags":["red"]}}}"#);
    let mut context = Context::default();
    arm_pre_call(&mut context, Some(&markers(&rows)), &mut request, active()).unwrap();
    assert!(context.model_hop_armed);
    assert_eq!(
        request,
        data(
            r#"{"model":"alias","litellm_params":{"metadata":{"tags":["red"]}},"metadata":{"guardrails":["model"]}}"#
        )
    );
}

#[test]
fn warns_for_inactive_compressor() {
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_max_level(Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = set_default(subscriber);
    let rows = catalog(&[UNKNOWN]);
    let mut context = Context::default();
    arm_pre_call(
        &mut context,
        Some(&markers(&rows)),
        &mut data(r#"{"model":"alias"}"#),
        active(),
    )
    .unwrap();
    let output = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(output.contains("inactive"));
    assert!(output.contains("mask"));
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
