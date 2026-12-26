use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::messages_chat_output::output::MessageResponse;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::api::messages_chat_output::response::response_message;
use betterlite_core::routes::{CallType, catalog::RouteCatalog};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::straiker::delivery::attempts::RandomDelay;
use betterlite_guardrails::straiker::delivery::blocked_turns::{BlockedTurns, system_clock};
use betterlite_guardrails::straiker::delivery::settings::StraikerSettings;
use betterlite_guardrails::straiker::delivery::transport::PooledPost;
use betterlite_guardrails::straiker::delivery::{ApplyRequest, DeliveryCall, StraikerDelivery};
use betterlite_guardrails::straiker::v3::answer_shape::AnthropicTranslator;
use betterlite_guardrails::straiker::v3::prompt_text::DavinciDecoder;
use betterlite_guardrails::straiker_webhook::context::ProviderNames;
use betterlite_guardrails::third_party_init_b::straiker::StraikerArgs;
use betterlite_guardrails::unified_dispatch::flags::{
    // ast-grep-ignore: no-long-names
    STREAMING_BUFFER_UNTIL_MODERATED,
    STREAMING_END_OF_STREAM_ONLY,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::source::CatalogStore;
use betterlite_prompts::arguments::json::Object as PromptObject;
use betterlite_prompts::response_tool_calls::structured::RouteCallTypes;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::vendor_hook::{HookFuture, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::fields::log_field;
use super::hooks::{APPLY, hook_apply_guardrail, hook_identity};
use crate::guardrail_dispatch::scan_vendors::convert;
pub(crate) fn build(
    ports: &ClassPorts,
    args: &StraikerArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let settings = StraikerSettings::resolve(args).map_err(InspectVendorError::from)?;
    let delay = RandomDelay::try_new().map_err(InspectVendorError::from)?;
    let blocked_turns = BlockedTurns::new(system_clock()).map_err(InspectVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(StraikerHook {
        delivery: StraikerDelivery {
            settings,
            transport: PooledPost {
                client: ports.client.clone(),
            },
            delay,
            blocked_turns,
        },
        model_cost: Arc::clone(&ports.model_cost),
        routes: Arc::clone(&ports.routes),
    })))
}
struct StraikerHook {
    delivery: StraikerDelivery<PooledPost, RandomDelay>,
    model_cost: Arc<CatalogStore>,
    routes: Arc<RouteCatalog>,
}
impl VendorHook for StraikerHook {
    hook_identity!("StraikerGuardrail", APPLY);
    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(true),
            ),
            (
                // ast-grep-ignore: no-long-names
                STREAMING_BUFFER_UNTIL_MODERATED.to_owned(),
                GuardrailValue::Boolean(true),
            ),
        ])
    }
    hook_apply_guardrail!(this, inputs, data, input_type, log, {
        let log_target = log.as_deref();
        let call_type = log_field(data, log_target, &["call_type", "litellm_call_type"]);
        let call_id = log_field(data, log_target, &["litellm_call_id"]);
        let trace_id = log_field(data, log_target, &["litellm_trace_id"]);
        let snapshot = this.model_cost.load();
        let providers = CatalogNames(snapshot.catalog.as_ref());
        let routes = CatalogRoutes(this.routes.as_ref());
        let decoder = DavinciDecoder::new();
        let translator = ChatTranslator;
        let call = DeliveryCall {
            call_type: call_type.as_deref(),
            litellm_call_id: call_id.as_deref(),
            litellm_trace_id: trace_id.as_deref(),
            provider_names: &providers,
            routes: &routes,
            mappings: &[],
            decoder: &decoder,
            translator: &translator,
        };
        let mut request = ApplyRequest {
            inputs,
            request_data: data,
            input_type,
            call: &call,
        };
        this.delivery.apply(&mut request).await
    });
}
struct CatalogNames<'catalog>(&'catalog ModelCatalog);
impl ProviderNames for CatalogNames<'_> {
    fn provider_for(&self, model: &str, _: Option<&str>, _: Option<&str>) -> Option<String> {
        Some(self.0.metadata(model)?.provider.to_owned())
    }
}
struct CatalogRoutes<'catalog>(&'catalog RouteCatalog);
impl RouteCallTypes<CallType> for CatalogRoutes<'_> {
    fn call_types_for_route(&self, route: &str) -> Option<Vec<CallType>> {
        self.0.call_types_for(route).ok().flatten().map(Vec::from)
    }
}
struct ChatTranslator;
impl AnthropicTranslator for ChatTranslator {
    fn translate(&self, response: &PromptObject) -> PromptObject {
        convert::<PromptObject, ResponseRecord>(response)
            .ok()
            .and_then(|record| response_message(&record, None, None).ok())
            .and_then(|message| convert::<MessageResponse, PromptObject>(&message).ok())
            .unwrap_or_else(|| response.clone())
    }
}
