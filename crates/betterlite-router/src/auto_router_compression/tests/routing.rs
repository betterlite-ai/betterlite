#![cfg(test)]

use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::{GuardrailInputType, GuardrailMessage};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use rstest::rstest;

use super::policy_from_litellm_params;
use super::routing::{Initialized, ReadThrough, messages_for_routing};
use super::tests::callback;

const LIVE: &str = r#"[{"role":"user","content":"[masked]","details":{"safe":true}}]"#;
const ROUTE: &str = r#"{"auto_router_routing_compression":"route"}"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    Changed,
    Empty,
    Absent,
    Failure,
    Missing,
    Other,
}

struct Registry {
    reply: Reply,
    lookups: AtomicUsize,
}

impl ReadThrough for Registry {
    type Guard = Reply;
    fn initialized(&self, name: &str) -> impl Future<Output = Option<Initialized<Reply>>> + Send {
        assert_eq!(name, "route");
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if self.reply == Reply::Missing {
            return ready(None);
        }
        let provider = if self.reply == Reply::Other {
            "lakera"
        } else {
            "compresr"
        };
        ready(Some(Initialized {
            callback: Arc::new(callback(Some(name), provider)),
            guard: Arc::new(self.reply),
        }))
    }
}

impl GuardrailContract for Reply {
    fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        request_data: &mut Object,
        input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        assert_eq!(input_type, GuardrailInputType::Request);
        assert!(logging_obj.is_none());
        let expected: Object =
            serde_json::from_str(&format!(r#"{{"messages":{LIVE},"model":"alias"}}"#)).unwrap();
        assert_eq!(*request_data, expected);
        request_data.insert(
            "compression_stats".to_owned(),
            GuardrailValue::SignedInteger(10),
        );
        let messages = inputs.structured_messages.take().unwrap();
        assert_eq!(
            messages,
            serde_json::from_str::<Vec<GuardrailMessage>>(LIVE).unwrap()
        );
        assert_eq!(inputs, GuardrailApiInputs::default());
        inputs.structured_messages = match self {
            Self::Changed => {
                Some(serde_json::from_str(r#"[{"role":"user","content":"short"}]"#).unwrap())
            }
            Self::Empty => Some(Vec::new()),
            Self::Absent => None,
            Self::Failure => return ready(Err(GuardrailFailure::Other("failed".to_owned()))),
            Self::Missing | Self::Other => panic!("must never receive messages"),
        };
        ready(Ok(inputs))
    }
}

#[rstest]
#[case::changed(Reply::Changed, r#"[{"role":"user","content":"short"}]"#)]
#[case::empty(Reply::Empty, "[]")]
#[case::absent(Reply::Absent, LIVE)]
#[case::missing(Reply::Missing, LIVE)]
#[case::wrong_kind(Reply::Other, LIVE)]
#[tokio::test]
async fn live_only(#[case] reply: Reply, #[case] expected: &str) {
    let registry = Registry {
        reply,
        lookups: AtomicUsize::default(),
    };
    let policy = policy_from_litellm_params(&serde_json::from_str(ROUTE).unwrap());
    let live: Vec<GuardrailMessage> = serde_json::from_str(LIVE).unwrap();
    let result = messages_for_routing(&registry, policy.as_ref(), Some(&live), Some("alias"))
        .await
        .unwrap();
    assert_eq!(registry.lookups.load(Ordering::Relaxed), 1);
    assert_eq!(result, Some(serde_json::from_str(expected).unwrap()));
    assert_eq!(
        live,
        serde_json::from_str::<Vec<GuardrailMessage>>(LIVE).unwrap()
    );
}

#[tokio::test]
async fn propagates_guardrail_failures() {
    let registry = Registry {
        reply: Reply::Failure,
        lookups: AtomicUsize::default(),
    };
    let policy = policy_from_litellm_params(&serde_json::from_str(ROUTE).unwrap());
    let live: Vec<GuardrailMessage> = serde_json::from_str(LIVE).unwrap();
    assert_eq!(
        messages_for_routing(&registry, policy.as_ref(), Some(&live), Some("alias"))
            .await
            .unwrap_err(),
        GuardrailFailure::Other("failed".to_owned())
    );
}

#[rstest]
#[case::absent("{}", Some(LIVE))]
#[case::off(r#"{"auto_router_routing_compression":"none"}"#, Some(LIVE))]
#[case::no_messages(ROUTE, None)]
#[case::empty(ROUTE, Some("[]"))]
#[tokio::test]
async fn skips_lookup(#[case] params: &str, #[case] messages: Option<&str>) {
    let registry = Registry {
        reply: Reply::Other,
        lookups: AtomicUsize::default(),
    };
    let policy = policy_from_litellm_params(&serde_json::from_str(params).unwrap());
    let live: Option<Vec<GuardrailMessage>> =
        messages.map(|text| serde_json::from_str(text).unwrap());
    assert_eq!(
        messages_for_routing(&registry, policy.as_ref(), live.as_deref(), None)
            .await
            .unwrap(),
        None
    );
    assert_eq!(registry.lookups.load(Ordering::Relaxed), 0);
}
