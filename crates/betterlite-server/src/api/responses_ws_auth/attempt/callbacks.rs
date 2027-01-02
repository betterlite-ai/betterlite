use crate::app::inference::google_sdk_call::converted;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_logging::adapters::limiter::shared::SharedModelGroups;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::responses_stream_events::ProjectQuotaCallback;
use betterlite_core::api::responses_ws_frame_policy::{InputGuardrail, RequestData};
use betterlite_error::error::{ErrorClass, details::RateLimitDetails};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::callback::CallbackSpec;
use betterlite_guardrails::guardrail_startup::legacy::plan_legacy_callbacks;
use betterlite_guardrails::presidio_actions::tokens::unmask_pii_text;
use betterlite_guardrails::presidio_response::wire::{
    AnthropicMessage, ContentItem, ContentPart, ResponseBody,
};
use betterlite_guardrails::presidio_runtime::{PresidioGuard, data::to_request_data};
use betterlite_openai::api::responses_shapes::websocket::PresidioGuardrailCallback;
use betterlite_rate_limit::model_descriptors::ModelDescriptorBuilder;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::provider_attribution::RateLimitErrorAttribution;
use betterlite_rate_limit::token_reservations::{TokenReservationError, TokenReservations};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;
struct Quota(Arc<RateLimitPreCallHook>);
#[async_trait]
impl ProjectQuotaCallback for Quota {
    async fn enforce_frame_quota(
        &self,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        requested_model: Option<&str>,
        estimated_input_tokens: i64,
        estimated_output_tokens: i64,
    ) -> Result<(), ErrorClass> {
        let hook = &self.0;
        let descriptors = ModelDescriptorBuilder {
            window_size: hook.assembly.settings.window_size,
            resolver: Box::new(SharedModelGroups(Arc::clone(&hook.model_groups))),
        };
        let reservations = TokenReservations {
            settlement: hook.assembly.settlement(),
            adjustments: &hook.assembly.adjustments,
            descriptors: &descriptors,
            attribution: RateLimitErrorAttribution {
                requested_model,
                native: hook.native.as_ref(),
                router: hook.router.as_deref(),
            },
        };
        reservations
            .enforce_frame_project_io_quota(
                user_api_key_dict,
                requested_model,
                estimated_input_tokens,
                estimated_output_tokens,
            )
            .await
            .map_err(|error| {
                let class = plain_error(&error.to_string());
                if let TokenReservationError::RateLimited(limit) = error
                    && let ErrorClass::Unclassified(context) = class
                {
                    return ErrorClass::RateLimit(Box::new(RateLimitDetails {
                        context: *context,
                        category: limit.category,
                        dimension: limit.rate_limit_type,
                        headers: BTreeMap::new(),
                    }));
                }
                class
            })
    }
}
pub(crate) struct Guard<'call>(&'call PresidioGuard, &'call Mutex<RequestData>);
impl PresidioGuardrailCallback for Guard<'_> {
    type Settings = BTreeMap<String, GuardrailValue>;
    type Error = GuardrailFailure;
    fn presidio_settings(&self, data: &RequestData) -> Option<Self::Settings> {
        converted(data).ok()
    }
    async fn check_pii<'call>(
        &'call self,
        text: &'call str,
        output_parse_pii: bool,
        presidio_config: Option<&'call Self::Settings>,
        _data: &'call RequestData,
    ) -> Result<String, Self::Error> {
        let mut data = presidio_config.cloned().unwrap_or_default();
        if !output_parse_pii {
            return self.mask_output(text, &mut data).await;
        }
        if let Some(raw) = self.1.lock().await.get("metadata")
            && let Ok(metadata) = serde_json::from_str(raw.get())
        {
            data.insert("metadata".to_owned(), metadata);
        }
        let inputs = GuardrailApiInputs {
            texts: Some(vec![text.to_owned()]),
            images: None,
            tools: None,
            tool_calls: None,
            structured_messages: None,
            model: None,
            stream_holdback_chars: None,
        };
        let result = self
            .0
            .apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
            .await?;
        if let Some(metadata) = to_request_data(&data)?.shift_remove("metadata") {
            self.1.lock().await.insert("metadata".to_owned(), metadata);
        }
        let masked = result.texts.and_then(|mut items| items.pop());
        Ok(masked.unwrap_or_default())
    }
}
impl Guard<'_> {
    async fn mask_output(
        &self,
        text: &str,
        data: &mut BTreeMap<String, GuardrailValue>,
    ) -> Result<String, GuardrailFailure> {
        let part = ContentPart {
            kind: Some("text".to_owned()),
            text: Some(text.to_owned()),
            extra: BTreeMap::new(),
        };
        let mut body = ResponseBody::Anthropic(AnthropicMessage {
            content: Some(vec![ContentItem::Object(part)]),
            extra: BTreeMap::new(),
        });
        self.0.post_call_success(data, &mut body).await?;
        if let ResponseBody::Anthropic(message) = body
            && let Some(ContentItem::Object(block)) =
                message.content.and_then(|mut items| items.pop())
        {
            return Ok(block.text.unwrap_or_default());
        }
        Ok(String::new())
    }
}
#[derive(Default)]
pub(crate) struct Policies<'call> {
    pub(crate) input: Vec<InputGuardrail<'static, Guard<'call>>>,
    pub(crate) output: Vec<Guard<'call>>,
    pub(crate) quota: Vec<Arc<dyn ProjectQuotaCallback>>,
}
pub(crate) async fn collect<'call>(
    state: &ServerState,
    listed: &'call [Arc<dyn ProxyCallback>],
    pending: &'call Mutex<RequestData>,
) -> Policies<'call> {
    let mut policies = Policies::default();
    if let Some(set) = state.shared.proxy_logging.limiter.get() {
        let quota = Quota(Arc::clone(&set.limiter));
        policies.quota.push(Arc::new(quota));
    }
    let mut unnamed = legacy_flags(state).into_iter();
    let handler = state.shared.guardrails.runtime.handler().read().await;
    let mut named = handler.all_callbacks().filter_map(|callback| {
        if let CallbackSpec::Presidio(args) = &callback.spec {
            return Some((args.output_parse_pii == Some(true), args.apply_to_output));
        }
        None
    });
    for callback in listed {
        let Some(live) = callback.guardrail().and_then(|held| held.as_live()) else {
            continue;
        };
        let LiveGuardrail::Presidio(guard) = live.live.as_ref() else {
            continue;
        };
        let (input, output) = if live.base.settings.guardrail_name.is_some() {
            named.next().unwrap_or_default()
        } else {
            unnamed.next().unwrap_or_default()
        };
        if input {
            policies.input.push(InputGuardrail {
                callback: Guard(guard, pending),
                unmask_pii_text: &unmask_pii_text,
            });
        }
        if output {
            policies.output.push(Guard(guard, pending));
        }
    }
    policies
}
fn legacy_flags(state: &ServerState) -> Vec<(bool, bool)> {
    let sections = &state.config.sections;
    let legacy = plan_legacy_callbacks(&sections.legacy_guardrails.items, &|_| false);
    let configured = &sections.callback_settings.callbacks;
    let hooks = &sections.hook_callback_args.args;
    let direct = configured.iter().map(|name| (name, hooks.get(name)));
    let planned = legacy
        .callbacks
        .iter()
        .map(|name| (name, legacy.callback_args.get(name)));
    direct
        .chain(planned)
        .filter(|(name, _)| *name == "presidio")
        .map(|(_, args)| {
            let enabled = GuardrailValue::Boolean(true);
            let flag = |key: &str| args.and_then(|values| values.get(key)) == Some(&enabled);
            (flag("output_parse_pii"), flag("apply_to_output"))
        })
        .collect()
}
