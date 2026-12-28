mod construction;
pub mod error;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::pillar_runtime::Settings;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::source::CatalogStore;

use self::error::PillarRuntimeError;
use crate::guardrail_base::GuardrailBase;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_message_scope::Object;
use crate::guardrail_selection::gate::GuardrailSelection as _;
use crate::pillar::api_call::call_pillar_api;
use crate::pillar::error::PillarError;
use crate::pillar::error_fallback::handle_api_error;
use crate::pillar::headers::{KeyContext, prepare_headers};
use crate::pillar::model_provider::CatalogResolver;
use crate::pillar::payload::prepare_payload;
use crate::pillar::response::process_pillar_response;
use crate::pillar::settings::PillarSettings;
use crate::third_party_init_b::pillar::PillarArgs;

pub type RecordApplied = fn(&mut Object, Option<&str>);

#[derive(Debug)]
pub struct PillarGuard {
    base: GuardrailBase,
    settings: PillarSettings,
    client: reqwest::Client,
    // the live cost map; each scan loads it once to name the request model's provider
    model_cost: Arc<CatalogStore>,
}

// Only the selection event and the debug label differ between the two request hooks.
macro_rules! request_hook {
    ($name:ident, $event:ident, $stage:literal) => {
        pub async fn $name<'data>(
            &self,
            data: &'data mut Object,
            key: &KeyContext,
            record: RecordApplied,
        ) -> Result<&'data Object, GuardrailFailure> {
            self.request_hook(data, key, record, (GuardrailEventHooks::$event, $stage))
                .await
        }
    };
}

impl PillarGuard {
    pub fn new(
        args: &PillarArgs,
        settings: &Settings,
        mut base: GuardrailBase,
        client: reqwest::Client,
    ) -> Result<Self, PillarRuntimeError> {
        let resolved = construction::resolve(args, settings)?;
        base.settings.timeout = Some(resolved.timeout.as_secs_f64());
        Ok(Self {
            base,
            settings: resolved,
            client,
            model_cost: Arc::default(),
        })
    }

    #[must_use]
    pub fn with_catalog(mut self, model_cost: Arc<CatalogStore>) -> Self {
        self.model_cost = model_cost;
        self
    }

    fn enabled(&self, data: &Object, event: GuardrailEventHooks, stage: &str) -> bool {
        if matches!(
            self.base
                .should_run_guardrail(data, event, &BTreeSet::new()),
            Ok(true)
        ) {
            return true;
        }
        let name = self
            .base
            .settings
            .guardrail_name
            .as_deref()
            .unwrap_or("None");
        tracing::debug!("Pillar Guardrail: {stage} scanning disabled for {name}");
        false
    }

    request_hook!(pre_call, PreCall, "Pre-call");
    request_hook!(moderation, DuringCall, "During-call");

    async fn request_hook<'data>(
        &self,
        data: &'data mut Object,
        key: &KeyContext,
        record: RecordApplied,
        (event, stage): (GuardrailEventHooks, &str),
    ) -> Result<&'data Object, GuardrailFailure> {
        if !self.enabled(data, event, stage) {
            return Ok(data);
        }
        tracing::debug!("Pillar Guardrail: {stage} hook");
        self.run(data, key).await?;
        record(data, self.base.settings.guardrail_name.as_deref());
        Ok(data)
    }

    pub async fn post_call_success<'response>(
        &self,
        data: &mut Object,
        key: &KeyContext,
        response: &'response GuardrailValue,
        record: RecordApplied,
    ) -> Result<&'response GuardrailValue, GuardrailFailure> {
        if !self.enabled(data, GuardrailEventHooks::PostCall, "Post-call") {
            return Ok(response);
        }
        tracing::debug!("Pillar Guardrail: Post-call hook");
        let Some(mut conversation) = conversation_copy(data, response) else {
            tracing::debug!(
                "Pillar Guardrail: No response content to scan, skipping post-call analysis"
            );
            return Ok(response);
        };
        let failure = self.run(&mut conversation, key).await.err();
        // A shallow copy shares existing metadata even when the scan raises a detection.
        let bucket = if data.contains_key("litellm_metadata") {
            "litellm_metadata"
        } else {
            "metadata"
        };
        if let (Some(slot @ GuardrailValue::Object(_)), Some(updated)) =
            (data.get_mut(bucket), conversation.remove(bucket))
        {
            *slot = updated;
        }
        if let Some(error) = failure {
            return Err(error);
        }
        record(data, self.base.settings.guardrail_name.as_deref());
        Ok(response)
    }

    pub async fn run<'data>(
        &self,
        data: &'data mut Object,
        key: &KeyContext,
    ) -> Result<&'data Object, GuardrailFailure> {
        let empty = match data.get("messages") {
            None | Some(GuardrailValue::Null) => true,
            Some(GuardrailValue::Array(items)) => items.is_empty(),
            Some(_) => false,
        };
        if empty {
            tracing::debug!("Pillar Guardrail: No messages detected, bypassing security scan");
            return Ok(data);
        }
        let Err(error) = self.scan(data, key).await else {
            return Ok(data);
        };
        if let PillarError::Http(failure) = error {
            return Err(failure);
        }
        tracing::error!("Pillar Guardrail: API communication failed - {error}");
        if let Err(fallback) = handle_api_error(&error, data.clone(), &self.settings) {
            if let PillarError::Http(failure) = fallback {
                return Err(failure);
            }
            return Err(GuardrailFailure::Other(fallback.to_string()));
        }
        Ok(data)
    }

    async fn scan(&self, data: &mut Object, key: &KeyContext) -> Result<(), PillarError> {
        let headers = prepare_headers(&self.settings, key)?;
        let snapshot = self.model_cost.load();
        let payload = prepare_payload(
            data,
            &CatalogResolver {
                catalog: &snapshot.catalog,
                known_model_names: &BTreeSet::new(),
                custom_providers: &BTreeSet::new(),
                environment: &BTreeMap::new(),
                registry: &JSONProviderRegistry::default(),
            },
        )?;
        let answer = call_pillar_api(&self.client, &self.settings, &headers, &payload).await?;
        process_pillar_response(&answer, data, &self.settings)
    }
}

fn conversation_copy(data: &Object, response: &GuardrailValue) -> Option<Object> {
    let GuardrailValue::Object(body) = response else {
        return None;
    };
    let GuardrailValue::Array(choices) = body.get("choices")? else {
        return None;
    };
    let mut replies = choices
        .iter()
        .filter_map(|choice| {
            let GuardrailValue::Object(fields) = choice else {
                return None;
            };
            match fields.get("message") {
                Some(message @ GuardrailValue::Object(_)) => Some(message.clone()),
                _ => None,
            }
        })
        .peekable();
    replies.peek()?;
    let mut conversation = data.clone();
    let messages = conversation
        .entry("messages".to_owned())
        .or_insert(GuardrailValue::Null);
    if let GuardrailValue::Array(history) = messages {
        history.extend(replies);
    } else {
        *messages = GuardrailValue::Array(replies.collect());
    }
    Some(conversation)
}
