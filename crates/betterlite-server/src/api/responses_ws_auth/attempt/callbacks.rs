use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_logging::adapters::limiter::shared::SharedModelGroups;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::responses_stream_events::ProjectQuotaCallback;
use betterlite_core::api::responses_ws_frame_policy::{InputGuardrail, RequestData};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::RateLimitDetails;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::callback::CallbackSpec;
use betterlite_guardrails::guardrail_startup::legacy::plan_legacy_callbacks;
use betterlite_guardrails::presidio_actions::tokens::unmask_pii_text;
use betterlite_guardrails::presidio_runtime::PresidioGuard;
use betterlite_openai::api::responses_shapes::websocket::PresidioGuardrailCallback;
use betterlite_rate_limit::model_descriptors::ModelDescriptorBuilder;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::provider_attribution::RateLimitErrorAttribution;
use betterlite_rate_limit::token_reservations::{TokenReservationError, TokenReservations};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Quota(Arc<RateLimitPreCallHook>);

#[async_trait]
impl ProjectQuotaCallback for Quota {
    async fn enforce_frame_quota(
        &self,
        user: Option<&UserAPIKeyAuth>,
        model: Option<&str>,
        input: i64,
        output: i64,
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
                requested_model: model,
                native: hook.native.as_ref(),
                router: hook.router.as_deref(),
            },
        };
        reservations
            .enforce_frame_project_io_quota(user, model, input, output)
            .await
            .map_err(|error| {
                let class = plain_error(&error.to_string());
                if let TokenReservationError::RateLimited(limit) = error
                    && let ErrorClass::Unclassified(context) = &class
                {
                    return ErrorClass::RateLimit(Box::new(RateLimitDetails {
                        context: context.as_ref().clone(),
                        category: limit.category,
                        dimension: limit.rate_limit_type,
                        headers: BTreeMap::new(),
                    }));
                }
                class
            })
    }
}

pub(crate) struct Guard<'call>(&'call PresidioGuard);

impl PresidioGuardrailCallback for Guard<'_> {
    type Settings = BTreeMap<String, GuardrailValue>;
    type Error = GuardrailFailure;

    fn presidio_settings(&self, data: &RequestData) -> Option<Self::Settings> {
        serde_json::to_string(data)
            .and_then(|encoded| serde_json::from_str(&encoded))
            .ok()
    }

    async fn check_pii<'call>(
        &'call self,
        text: &'call str,
        output_parse_pii: bool,
        settings: Option<&'call Self::Settings>,
        _data: &'call RequestData,
    ) -> Result<String, Self::Error> {
        let mut data = settings.cloned().unwrap_or_default();
        let kind = if output_parse_pii {
            GuardrailInputType::Request
        } else {
            GuardrailInputType::Response
        };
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
            .apply_guardrail(inputs, &mut data, kind, None)
            .await?;
        Ok(result
            .texts
            .and_then(|mut items| items.pop())
            .unwrap_or_default())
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
) -> Policies<'call> {
    let mut policies = Policies::default();
    if let Some(set) = state.shared.proxy_logging.limiter.get() {
        policies
            .quota
            .push(Arc::new(Quota(Arc::clone(&set.limiter))));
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
                callback: Guard(guard),
                unmask_pii_text: &unmask_pii_text,
            });
        }
        if output {
            policies.output.push(Guard(guard));
        }
    }
    policies
}

fn legacy_flags(state: &ServerState) -> Vec<(bool, bool)> {
    let sections = &state.config.sections;
    let legacy = plan_legacy_callbacks(&sections.legacy_guardrails.items, &|_| false);
    sections
        .callback_settings
        .callbacks
        .iter()
        .filter(|name| *name == "presidio")
        .map(|name| sections.hook_callback_args.args.get(name))
        .chain(
            legacy
                .callbacks
                .iter()
                .filter(|name| *name == "presidio")
                .map(|name| legacy.callback_args.get(name)),
        )
        .map(|args| {
            let flag = |key: &str| {
                matches!(
                    args.and_then(|values| values.get(key)),
                    Some(GuardrailValue::Boolean(true))
                )
            };
            (flag("output_parse_pii"), flag("apply_to_output"))
        })
        .collect()
}
