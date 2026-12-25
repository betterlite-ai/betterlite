use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::unified_dispatch::registry::{
    TranslationRegistry, resolve_endpoint_translation,
};
use betterlite_policy::response_retrieval::PolicyPipelines;
use futures_util::{Stream, StreamExt as _, stream};

use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::pipeline_executor::step::PipelineTranslation;
use crate::guardrails::proxy_stream_wrapper::enrichment::{UpstreamBoundary, enrich_stream};
use crate::guardrails::proxy_stream_wrapper::env::{
    CallbackSet, ItemStream, IteratorCall, IteratorEntry, PipelineRunner, PipelineSource,
    SharedRequestData, StageRequestData, StreamingCallback,
};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::proxy_stream_wrapper::guarded::{GuardMode, GuardedStream};
use crate::guardrails::proxy_stream_wrapper::kind::{effective_kind, stream_requires_translation};
use crate::guardrails::proxy_stream_wrapper::pipeline_gate::{GateParams, gate_with_pipelines};
use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging;

// Everything the streaming response generator owns for one stream
pub struct ProxyStreamWrapper<'request, T, R>
where
    T: PipelineTranslation,
    R: PipelineRunner<T>,
{
    pub callbacks: &'request dyn CallbackSet,
    pub pipelines: &'request dyn PipelineSource,
    pub runner: &'request R,
    pub registry: &'request TranslationRegistry<T>,
    pub routes: &'request RouteCatalog,
    pub principal: &'request Principal,
    pub tool_calls: &'request Arc<DualLocalCache>,
    pub request_route: Option<&'request str>,
    pub logging: Option<&'request dyn ParkedStreamLogging>,
    // the armed request's own request data: its deferred stream log reads the stage writes from here
    pub live_data: Option<&'request SharedRequestData>,
}

impl<T, R> ProxyStreamWrapper<'_, T, R>
where
    T: PipelineTranslation,
    R: PipelineRunner<T>,
{
    pub fn wrap<'stream, S>(
        &'stream self,
        response: S,
        user_api_key_dict: &'stream UserApiKey,
        request_data: &'stream mut RequestData,
    ) -> impl Stream<Item = Result<StreamItem, StreamWrapError>> + Send + 'stream
    where
        S: Stream<Item = Result<StreamItem, UpstreamError>> + Send + 'stream,
        T: 'stream,
        R: 'stream,
    {
        let overrides = self.callbacks.iterator_overrides();
        let pipelines = self
            .pipelines
            .streamable_post_call_pipelines(&*request_data, user_api_key_dict);
        if overrides.is_empty() && pipelines.is_empty() {
            return GuardedStream {
                inner: Some(upstream_items(response)),
                served: Vec::new(),
                mode: GuardMode::Passthrough,
                finished: false,
                logging: self.logging,
                request_data,
                shared: None,
            };
        }
        self.chain_guarded(WrapParams {
            response,
            user_api_key_dict,
            request_data,
            overrides,
            pipelines,
        })
    }

    // Every override wraps the previous stream, then the pipeline gate runs over the result
    fn chain_guarded<'stream, S>(
        &'stream self,
        params: WrapParams<'stream, S>,
    ) -> GuardedStream<'stream>
    where
        S: Stream<Item = Result<StreamItem, UpstreamError>> + Send + 'stream,
        T: 'stream,
        R: 'stream,
    {
        self.pipelines
            .merge_model_level_guardrails(params.request_data);
        let plans = match self.plans(params.overrides, &params.pipelines, &*params.request_data) {
            Ok(plans) => plans,
            Err(error) => {
                return GuardedStream {
                    inner: Some(Box::pin(stream::iter([Err(error)]))),
                    served: Vec::new(),
                    mode: GuardMode::Silent,
                    finished: false,
                    logging: self.logging,
                    request_data: params.request_data,
                    shared: None,
                };
            }
        };
        let shared = self.stage_data(params.request_data);
        let mut current = upstream_items(params.response);
        for plan in plans {
            current = stage(
                current,
                plan,
                params.user_api_key_dict,
                SharedRequestData::clone(&shared),
            );
        }
        let gated_stream = self.gate(current, params.pipelines, &shared);
        GuardedStream {
            inner: Some(gated_stream),
            served: Vec::new(),
            mode: GuardMode::Guarded,
            finished: false,
            logging: self.logging,
            request_data: params.request_data,
            shared: Some(shared),
        }
    }

    // LiteLLM's closure holds the live request data, so an armed request's handle takes the data over
    fn stage_data(&self, request_data: &mut RequestData) -> SharedRequestData {
        let data = mem::take(request_data);
        let Some(live) = self.live_data else {
            return SharedRequestData(Arc::new(Mutex::new(data)));
        };
        *live.0.lock().unwrap_or_else(PoisonError::into_inner) = data;
        SharedRequestData::clone(live)
    }

    // The kind choice for every override, with the route test and the pipeline-gated names around it
    fn plans(
        &self,
        overrides: Vec<IteratorEntry>,
        pipelines: &PolicyPipelines,
        request_data: &RequestData,
    ) -> Result<Vec<StagePlan>, StreamWrapError> {
        let needs_translation = stream_requires_translation(self.routes, self.request_route);
        let gated = self.pipelines.gated_names(pipelines);
        select_all(overrides, request_data, &gated, needs_translation)
    }

    fn gate<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        pipelines: PolicyPipelines,
        shared: &SharedRequestData,
    ) -> ItemStream<'stream>
    where
        T: 'stream,
        R: 'stream,
    {
        if pipelines.is_empty() {
            return source;
        }
        let Some((call_type, translation)) =
            resolve_endpoint_translation(self.registry, self.routes, self.request_route, None)
        else {
            return source;
        };
        gate_with_pipelines(
            source,
            GateParams {
                source: self.pipelines,
                pipelines,
                principal: self.principal,
                tool_calls: self.tool_calls,
                call_type,
                translation,
                shared: SharedRequestData::clone(shared),
                runner: self.runner,
            },
        )
    }
}

// What one request's wrapped chain needs; one value keeps the call under the argument limit
pub struct WrapParams<'stream, S> {
    pub response: S,
    pub user_api_key_dict: &'stream UserApiKey,
    pub request_data: &'stream mut RequestData,
    pub overrides: Vec<IteratorEntry>,
    pub pipelines: PolicyPipelines,
}

// One callback's hook and the kind it runs as
pub struct StagePlan {
    pub callback: Arc<dyn StreamingCallback>,
    pub kind: IteratorKind,
    pub buffer_until_moderated_default: bool,
}

enum Selected {
    Skip,
    Failure(StreamWrapError),
    Run(StagePlan),
}

// The skip rules and the kind choice for one callback, in LiteLLM's order
fn select(
    entry: IteratorEntry,
    request_data: &RequestData,
    gated: &BTreeSet<String>,
    needs_translation: bool,
) -> Selected {
    let IteratorEntry { callback, kind } = entry;
    if let Some(name) = callback.guardrail_name() {
        if gated.contains(name) {
            return Selected::Skip;
        }
        match callback.should_run_post_call(request_data) {
            Ok(true) => {}
            Ok(false) => return Selected::Skip,
            Err(source) => return Selected::Failure(StreamWrapError::from(source)),
        }
    }
    let buffer_until_moderated_default = kind == IteratorKind::Override;
    let selected = effective_kind(kind, needs_translation, callback.facts());
    Selected::Run(StagePlan {
        callback,
        kind: selected,
        buffer_until_moderated_default,
    })
}

fn select_all(
    overrides: Vec<IteratorEntry>,
    request_data: &RequestData,
    gated: &BTreeSet<String>,
    needs_translation: bool,
) -> Result<Vec<StagePlan>, StreamWrapError> {
    let mut plans = Vec::new();
    for entry in overrides {
        match select(entry, request_data, gated, needs_translation) {
            Selected::Skip => {}
            Selected::Failure(error) => return Err(error),
            Selected::Run(plan) => plans.push(plan),
        }
    }
    Ok(plans)
}

fn stage<'stream>(
    source: ItemStream<'stream>,
    plan: StagePlan,
    user_api_key_dict: &'stream UserApiKey,
    shared: SharedRequestData,
) -> ItemStream<'stream> {
    Box::pin(async_stream::stream! {
        let mut data = StageRequestData::new(&shared);
        {
            let boundary = UpstreamBoundary::default();
            let upstream = boundary.wrap(source);
            let callback: &dyn StreamingCallback = plan.callback.as_ref();
            let hooked = callback.iterator_hook(
                upstream,
                IteratorCall {
                    user_api_key_dict,
                    request_data: &mut data.current,
                    kind: plan.kind,
                    buffer_until_moderated_default: plan.buffer_until_moderated_default,
                },
            );
            let mut enriched =
                enrich_stream(callback, hooked, &boundary, SharedRequestData::clone(&shared));
            while let Some(item) = enriched.next().await {
                yield item;
            }
        }
        data.settle();
    })
}

fn upstream_items<'stream, S>(response: S) -> ItemStream<'stream>
where
    S: Stream<Item = Result<StreamItem, UpstreamError>> + Send + 'stream,
{
    Box::pin(async_stream::stream! {
        // S is any stream, so the generator must pin it before polling
        let mut pinned = Box::pin(response);
        while let Some(item) = pinned.next().await {
            yield item.map_err(StreamWrapError::from);
        }
    })
}
