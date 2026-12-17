use std::collections::BTreeSet;

use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::guardrails::model_armor::streams::chunk::Chunk;
use betterlite_core::guardrails::model_armor::streams::hook::{
    StreamHook, StreamSettings, buffered_stream,
};
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::model_armor::config::ModelArmorGuardrail;
use tokio::sync::mpsc::{Receiver, Sender};

use super::hook::ModelArmorVendor;
use super::stream_wire::{ArmorStreamWire, from_stream_item, to_stream_item};

pub(super) fn selected(
    guardrail: &ModelArmorGuardrail,
    data: &Object,
) -> Result<bool, GuardrailFailure> {
    match guardrail
        .base
        .should_run_guardrail(data, GuardrailEventHooks::PostCall, &BTreeSet::new())
    {
        Ok(allowed) => Ok(allowed),
        Err(error) => Err(GuardrailFailure::Other(error.to_string())),
    }
}

pub(super) async fn collect(mut input: Receiver<StreamItem>) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    while let Some(item) = input.recv().await {
        chunks.push(from_stream_item(item));
    }
    chunks
}

pub(super) async fn relay(mut input: Receiver<StreamItem>, output: Sender<StreamItem>) {
    while let Some(item) = input.recv().await {
        if output.send(item).await.is_err() {
            return;
        }
    }
}

pub(super) async fn send(chunks: Vec<Chunk>, output: Sender<StreamItem>) {
    for chunk in chunks {
        if output.send(to_stream_item(chunk)).await.is_err() {
            return;
        }
    }
}

pub(super) async fn run(
    vendor: &ModelArmorVendor,
    data: &mut Object,
    chunks: Vec<Chunk>,
) -> Result<Vec<Chunk>, GuardrailFailure> {
    let wire = ArmorStreamWire::new(&vendor.guardrail, &vendor.transport, vendor.clock.now());
    let guardrail_name = vendor
        .guardrail
        .base
        .settings
        .guardrail_name
        .as_deref()
        .unwrap_or_default();
    let result = buffered_stream(StreamHook {
        wire: &wire,
        request_data: data,
        guardrail_name,
        settings: StreamSettings {
            fail_on_error: vendor.fail_on_error,
            mask_response_content: vendor.guardrail.base.settings.mask_response_content,
        },
        chunks,
    })
    .await;
    match result {
        Ok(ready) => Ok(ready),
        Err(error) => Err(GuardrailFailure::Other(error.to_string())),
    }
}
