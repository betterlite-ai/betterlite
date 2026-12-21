use super::common::{
    APPLY, ClassBuildError, ClassPorts, GuardrailApiInputs, GuardrailBase, GuardrailInputType,
    GuardrailLogTarget, HookFuture, InspectVendorError, LiveGuardrail, Object, VendorHook,
    convert_json, hook_apply_guardrail, hook_identity, log_field,
};
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::api::messages_chat_output::response::response_message;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::straiker::delivery::attempts::RandomDelay;
use betterlite_guardrails::straiker::delivery::blocked_turns::{BlockedTurns, system_clock};
use betterlite_guardrails::straiker::delivery::settings::StraikerSettings;
use betterlite_guardrails::straiker::delivery::transport::PooledPost;
use betterlite_guardrails::straiker::delivery::{ApplyRequest, DeliveryCall, StraikerDelivery};
use betterlite_guardrails::straiker::v3::answer_shape::AnthropicTranslator;
use betterlite_guardrails::straiker::v3::prompt_text::DavinciDecoder;
use betterlite_guardrails::straiker_webhook::context::ProviderNames;
use betterlite_guardrails::third_party_init_b::straiker::StraikerArgs;
use betterlite_models::catalog::ModelCatalog;
use betterlite_prompts::arguments::json::Object as PromptObject;
use betterlite_prompts::response_tool_calls::structured::RouteCallTypes;
use std::sync::Arc;
pub(crate) fn build(
    ports: &ClassPorts,
    args: &StraikerArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let settings = StraikerSettings::resolve(args).map_err(InspectVendorError::from)?;
    let delay = RandomDelay::try_new().map_err(InspectVendorError::from)?;
    let blocked_turns = BlockedTurns::new(system_clock()).map_err(InspectVendorError::from)?;
    let delivery = StraikerDelivery {
        settings,
        transport: PooledPost {
            client: ports.client.clone(),
        },
        delay,
        blocked_turns,
    };
    Ok(LiveGuardrail::Vendor(Box::new(StraikerHook {
        delivery,
        catalog: Arc::clone(&ports.catalog),
        routes: Arc::clone(&ports.routes),
    })))
}
struct StraikerHook {
    delivery: StraikerDelivery<PooledPost, RandomDelay>,
    catalog: Arc<ModelCatalog>,
    routes: Arc<RouteCatalog>,
}
impl VendorHook for StraikerHook {
    hook_identity!("StraikerGuardrail", APPLY);
    hook_apply_guardrail!(this, inputs, data, input_type, log, {
        let log_target = log.as_deref();
        let call_type = log_field(data, log_target, &["call_type", "litellm_call_type"]);
        let call_id = log_field(data, log_target, &["litellm_call_id"]);
        let trace_id = log_field(data, log_target, &["litellm_trace_id"]);
        let providers = CatalogNames(this.catalog.as_ref());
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
    fn provider_for(
        &self,
        model: &str,
        _api_base: Option<&str>,
        _api_key: Option<&str>,
    ) -> Option<String> {
        let metadata = self.0.metadata(model)?;
        Some(metadata.provider.to_owned())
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
        convert_json::<ResponseRecord, _>(response)
            .ok()
            .and_then(|record| response_message(&record, None, None).ok())
            .and_then(|message| convert_json::<PromptObject, _>(&message).ok())
            .unwrap_or_else(|| response.clone())
    }
}
