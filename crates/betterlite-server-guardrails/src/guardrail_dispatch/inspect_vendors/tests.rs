#![cfg(test)]

pub(in crate::guardrail_dispatch) mod fixtures;
mod purview;
pub(in crate::guardrail_dispatch) mod test_ports;
mod units;
pub(in crate::guardrail_dispatch) mod vendor_support;
mod vendors;

use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_BUFFER_UNTIL_MODERATED, STREAMING_END_OF_STREAM_ONLY,
};

use super::super::live::LiveGuardrail;

#[tokio::test]
async fn streaming_attributes_answer_straiker_fixed_flags_whatever_the_config_says() {
    let (live, _base) = test_ports::live(
        "straiker-stream",
        r#"{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test","streaming_end_of_stream_only":false,"streaming_buffer_until_moderated":false}"#,
    )
    .await;
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("straiker did not build as a vendor hook");
    };
    assert_eq!(
        hook.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(true),
            ),
            (
                STREAMING_BUFFER_UNTIL_MODERATED.to_owned(),
                GuardrailValue::Boolean(true),
            ),
        ])
    );
}
