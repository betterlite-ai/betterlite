use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;

use async_stream::stream;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GlobalSkipFlags;
use betterlite_guardrails::guardrail_translation::GuardrailToApply;
use betterlite_guardrails::unified_dispatch::registry::resolve_endpoint_translation;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrail_dispatch::ports::CallerToolCalls as _;
use futures_util::StreamExt as _;
use futures_util::stream::iter as stream_of;
use serde::Deserialize;

use super::error::TranslationsError;
use super::registry::{ProductionRegistry, translations};
use crate::guardrails::callback_caps::traits::GuardrailCallback;
use crate::guardrails::hook_execution::execute::GuardrailBases;
use crate::guardrails::post_call_hooks::chunk::{StreamTranslation, StreamTranslationSource};
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_guardrail::translation::VariantFlags as _;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::guardrails::unified_stream_hook::run::run_streaming_iterator_hook;
use crate::guardrails::unified_stream_hook::{HookGuardrail, StreamFlagSources, StreamHookParams};
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::stream_guardrails::{CallbackContract, StreamTranslations};
use crate::state::ServerState;

const NO_SETTINGS: &str = "has no guardrail settings to scan the streamed response with";

// The one registry ProxyLogging keeps, read by the post-call chunk gate and the stream wrapper
pub struct RegistryTranslations {
    pub registry: Arc<ProductionRegistry>,
    pub routes: RouteCatalog,
    // the CustomGuardrail settings the streaming hook's gate and mask flag read
    pub bases: Arc<dyn GuardrailBases>,
    pub global_flags: GlobalSkipFlags,
    // the one tool-call store, read through the view of the key the stream was authenticated with
    pub tool_calls: CallerToolCallStore,
}

// user_api_key_dict.request_route, the only key field the stream gate reads
#[derive(Deserialize)]
struct KeyRoute {
    request_route: Option<String>,
}

pub fn stream_translations(
    state: &ServerState,
    bases: Arc<dyn GuardrailBases>,
) -> Result<RegistryTranslations, TranslationsError> {
    let registry = translations(&state.shared.proxy_logging).ok_or(TranslationsError::Missing)?;
    let skip = &state.config.sections.guardrail_message_skip;
    Ok(RegistryTranslations {
        registry,
        routes: RouteCatalog::parse(CATALOG)?,
        bases,
        global_flags: GlobalSkipFlags {
            skip_system_message: skip.skip_system_message,
            skip_tool_message: skip.skip_tool_message,
        },
        tool_calls: CallerToolCallStore::of_server(state),
    })
}

impl RegistryTranslations {
    // LiteLLM's guardrail_to_apply: the callback with its own skip flags, run for the caller's key
    fn applied_guardrail(
        &self,
        guardrail: CallbackContract,
        base: &GuardrailBase,
        user_api_key_dict: &UserApiKey,
    ) -> Result<GuardrailToApply<CallbackContract>, TranslationsError> {
        let fields: BTreeMap<String, JsonData> = convert(user_api_key_dict)?;
        let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
        let projection = Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        };
        let skip_flags = guardrail
            .0
            .guardrail()
            .map(GuardrailCallback::skip_flags)
            .unwrap_or_default();
        Ok(GuardrailToApply {
            guardrail: Arc::new(guardrail),
            guardrail_name: base.settings.guardrail_name.clone(),
            principal: principal_from_key(&key, projection),
            tool_calls: self.tool_calls.for_key(Some(&key)),
            skip_flags,
            global_flags: self.global_flags,
        })
    }
}

impl StreamTranslationSource for RegistryTranslations {
    fn translation(&self, user_api_key_dict: &UserAPIKeyAuth) -> StreamTranslation {
        match convert::<_, KeyRoute>(user_api_key_dict) {
            Ok(key) => self.route_translation(key.request_route.as_deref()),
            Err(error) => {
                tracing::error!(%error, "the key's request route did not read, so no translation gates the stream");
                StreamTranslation::Absent
            }
        }
    }
}

impl StreamTranslations for RegistryTranslations {
    // LiteLLM's _streaming_pipeline_translation: the route's translation, never one inferred from a chunk
    fn route_translation(&self, request_route: Option<&str>) -> StreamTranslation {
        let registry = Arc::as_ref(&self.registry);
        match resolve_endpoint_translation(registry, &self.routes, request_route, None) {
            Some((_call_type, translation)) => StreamTranslation::Present {
                assembles: translation.assembles_streamed_response(),
            },
            None => StreamTranslation::Absent,
        }
    }

    fn iterator_hook<'stream>(
        &'stream self,
        guardrail: CallbackContract,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
        request_route: Option<&'stream str>,
    ) -> HookStream<'stream> {
        let Some(base) = self.bases.base(guardrail.0.as_ref()) else {
            let callback = guardrail.0.guardrail();
            let name = callback.and_then(GuardrailCallback::guardrail_name);
            return stopped(name.unwrap_or("None"), NO_SETTINGS);
        };
        let attributes = guardrail
            .0
            .guardrail()
            .map(GuardrailCallback::streaming_attributes)
            .unwrap_or_default();
        let applied = match self.applied_guardrail(guardrail, &base, call.user_api_key_dict) {
            Ok(applied) => applied,
            Err(error) => {
                let name = base.settings.guardrail_name.as_deref();
                return stopped(name.unwrap_or("None"), &error.to_string());
            }
        };
        Box::pin(stream! {
            let params = StreamHookParams {
                guardrail: Some(HookGuardrail { guardrail: &applied, base: &base }),
                registry: Arc::as_ref(&self.registry),
                routes: &self.routes,
                request_data: call.request_data,
                user_api_key_dict: call.user_api_key_dict,
                request_route,
                flags: StreamFlagSources {
                    attributes,
                    guardrail_config: BTreeMap::new(),
                    optional_params: BTreeMap::new(),
                },
                buffer_until_moderated_default: call.buffer_until_moderated_default,
            };
            let mut outputs = pin!(run_streaming_iterator_hook(params, source));
            while let Some(output) = outputs.next().await {
                yield output;
            }
        })
    }
}

// A guardrail that cannot scan stops the stream instead of letting it through unscanned
fn stopped(guardrail_name: &str, reason: &str) -> HookStream<'static> {
    let failure = GuardrailFailure::Other(format!(
        "guardrail {guardrail_name} {reason}, so the stream stops"
    ));
    let error = StreamHookError::Loop(StreamLoopError::Guardrail { source: failure });
    Box::pin(stream_of([Err::<
        StreamOutput,
        StreamHookError<StreamWrapError>,
    >(error)]))
}
