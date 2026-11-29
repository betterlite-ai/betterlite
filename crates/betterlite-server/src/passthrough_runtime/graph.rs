use super::RuntimeInputs;
use super::assembly::early_exits;
use super::cost::B068Costs;
use super::media::{DeepgramBilling, tinyfish_billing, transcribe_logger};
use super::rates::CatalogSpeechRates;
use super::streams::{
    InterruptedUsage, LoggingObjects, MessageProbe, RouterViewModelIds, RuntimeResponseIds,
    StreamCosts, TinyfishStreams,
};
use crate::pass_through_logging::anthropic_batch::{
    AnthropicBatchLogging, ResponseIds, RouterModelIds,
};
use crate::pass_through_logging::anthropic_passthrough_logging::AnthropicPassthroughLogger;
use crate::pass_through_logging::background_tasks::BackgroundTasks;
use crate::pass_through_logging::base_passthrough_logging::{
    PassthroughChatLogger, PassthroughPayload, ResponsePayloadBuilder,
};
use crate::pass_through_logging::cohere_passthrough_logging::chat::CohereProvider;
use crate::pass_through_logging::cohere_passthrough_logging::embedding::CohereEmbeddingLogging;
use crate::pass_through_logging::gemini_passthrough_logging::GeminiPassthroughLogger;
use crate::pass_through_logging::openai_passthrough_logging::OpenAiPassthroughLogger;
use crate::pass_through_logging::openai_passthrough_logging::toolbox::OpenAiLoggingToolbox;
use crate::pass_through_logging::provider_dispatch::dispatcher::ProviderLogDispatcher;
use crate::pass_through_logging::provider_dispatch::handlers::{
    ProviderLogHandlers, ProviderLogServices,
};
use crate::pass_through_logging::provider_dispatch::vertex::VertexPassthroughLeaf;
use crate::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use crate::pass_through_logging::tinyfish::billing::TinyfishRunBilling;
use crate::pass_through_logging::vertex_batch_logging::VertexBatchLogging;
use crate::pass_through_logging::vertex_passthrough_handler::{
    VertexPassthroughError, VertexPassthroughHandler, VertexPassthroughInput,
};
use crate::pass_through_logging::vertex_predict_logging::VertexPredictLogger;
use crate::pass_through_logging::vertex_stream_collection::VertexStreamCollector;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_logging::passthrough_stream_lifecycle::cost_injection::StreamCostInjection;
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
use betterlite_logging::passthrough_stream_logging::types::{
    HandlerOutcome, ProviderChunkHandlers,
};
use std::sync::Arc;

pub(super) fn assemble(inputs: RuntimeInputs) -> super::PassThroughRuntime {
    let logger = Arc::new(PassThroughEndpointLogging {
        injected_log_dispatch: None,
    });
    let costs = Arc::new(B068Costs {
        service: Arc::clone(&inputs.cost_service),
        counter: Arc::clone(&inputs.billing_counter),
    });
    let rates = Arc::new(CatalogSpeechRates {
        prices: Arc::clone(&inputs.prices),
    });
    let tinyfish = Arc::new(tinyfish_billing(&inputs));
    let (parts, services) = provider_services(&inputs, &costs, Arc::clone(&tinyfish));
    let stream = stream_parts(&inputs, &costs, &parts);
    let dispatcher = Arc::new(ProviderLogDispatcher::new(ProviderLogHandlers::production(
        services,
    )));
    let transcribe = transcribe_logger(&inputs, Arc::clone(&rates));
    let early_exit = early_exits(&inputs, &logger, &transcribe, tinyfish);
    let completion = Arc::new(PassThroughSuccessCompletion::new(
        Arc::clone(&logger),
        Arc::clone(&dispatcher),
        early_exit,
    ));
    super::PassThroughRuntime {
        completion,
        passthrough: logger,
        dispatcher,
        chunk_handlers: stream.handlers,
        streaming: stream.streaming,
        speech_rates: rates,
        transcribe,
        logging_objects: stream.objects,
        tasks: inputs.tasks,
    }
}

// The leaves the stream router and the success path share beyond the provider services table.
struct ProviderParts {
    vertex: Arc<dyn VertexPassthroughLeaf>,
    anthropic: Arc<AnthropicPassthroughLogger>,
    gemini: Arc<GeminiPassthroughLogger>,
    vertex_stream: Arc<VertexStreamCollector>,
    openai: Arc<OpenAiPassthroughLogger>,
    tinyfish: Arc<TinyfishRunBilling>,
}

struct StreamParts {
    handlers: Arc<ProviderChunkHandlers>,
    streaming: super::StreamHandles,
    objects: Arc<LoggingObjects>,
}

fn provider_services(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    tinyfish: Arc<TinyfishRunBilling>,
) -> (ProviderParts, ProviderLogServices) {
    let payload: Arc<dyn PassthroughPayload> = Arc::new(ResponsePayloadBuilder::new(
        Arc::clone(costs),
        Arc::clone(&inputs.payload_builder),
        inputs.request_headers.clone(),
        inputs.validate_end_user_id_in_db,
    ));
    let parts = provider_leaves(inputs, costs, &payload, tinyfish);
    let services = log_services(inputs, costs, &payload, &parts);
    (parts, services)
}

fn provider_leaves(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    payload: &Arc<dyn PassthroughPayload>,
    tinyfish: Arc<TinyfishRunBilling>,
) -> ProviderParts {
    let background = BackgroundTasks {
        tasks: inputs.tasks.clone(),
    };
    let ids: Arc<dyn ResponseIds> = Arc::new(RuntimeResponseIds {
        identify: inputs.identify,
    });
    let model_ids: Arc<dyn RouterModelIds> = Arc::new(RouterViewModelIds {
        views: Arc::clone(&inputs.router_views),
    });
    let anthropic_batch = AnthropicBatchLogging::new(
        Some(Arc::clone(&model_ids)),
        None,
        Arc::clone(&ids),
        background.clone(),
    );
    let vertex_batch = VertexBatchLogging::new(Some(model_ids), None, ids, background);
    ProviderParts {
        vertex: Arc::new(VertexLeaf {
            handler: VertexPassthroughHandler::new(
                VertexPredictLogger::new(Arc::clone(costs)),
                vertex_batch,
                Arc::clone(costs),
            ),
        }),
        anthropic: Arc::new(AnthropicPassthroughLogger::new(
            anthropic_batch,
            Arc::clone(costs),
        )),
        gemini: Arc::new(GeminiPassthroughLogger::new(Arc::clone(costs))),
        vertex_stream: Arc::new(VertexStreamCollector {
            cost: Arc::clone(costs),
            counter: inputs.gemini_counter.clone(),
        }),
        openai: Arc::new(OpenAiPassthroughLogger::new(
            Arc::new(toolbox(inputs, costs)),
            Arc::clone(payload),
        )),
        tinyfish,
    }
}

fn log_services(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    payload: &Arc<dyn PassthroughPayload>,
    parts: &ProviderParts,
) -> ProviderLogServices {
    ProviderLogServices {
        gemini: Arc::clone(&parts.gemini),
        vertex: Arc::clone(&parts.vertex),
        anthropic: Arc::clone(&parts.anthropic),
        cohere_chat: PassthroughChatLogger::new(Arc::new(CohereProvider), Arc::clone(payload)),
        cohere_embedding: Arc::new(CohereEmbeddingLogging::new(
            Arc::clone(costs),
            Arc::clone(&inputs.payload_builder),
            inputs.embedding_engine.clone(),
        )),
        openai: Arc::clone(&parts.openai),
        tinyfish: Arc::clone(&parts.tinyfish),
        payload_builder: Arc::clone(&inputs.payload_builder),
        catalog: Arc::clone(&inputs.catalog),
        azure_lookup: Arc::clone(&inputs.prices),
        deepgram: Arc::new(DeepgramBilling {
            service: Arc::clone(&inputs.cost_service),
            counter: Arc::clone(&inputs.billing_counter),
        }),
        fal_lookup: Arc::clone(&inputs.prices),
        fal_queue_base: inputs.fal_queue_base.clone(),
    }
}

fn stream_parts(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    parts: &ProviderParts,
) -> StreamParts {
    let handlers = Arc::new(ProviderChunkHandlers {
        anthropic: Arc::clone(&parts.anthropic),
        vertex: Arc::clone(&parts.vertex_stream),
        gemini: Arc::clone(&parts.gemini),
        openai: Arc::clone(&parts.openai),
    });
    let objects = Arc::new(LoggingObjects::default());
    let tinyfish = Arc::new(TinyfishStreams {
        billing: Arc::clone(&parts.tinyfish),
        objects: Arc::clone(&objects),
    });
    let router = Arc::new(StreamLoggingRouter {
        providers: Arc::clone(&handlers),
        frames: Arc::new(MessageProbe),
        tinyfish,
    });
    let cost_injection: Arc<dyn StreamCostInjection> = Arc::new(StreamCosts {
        enabled: inputs.cost_injection_enabled,
        recorder: Arc::clone(&inputs.stream_recorder),
        calculator: Arc::clone(&inputs.stream_calculator),
    });
    StreamParts {
        handlers,
        streaming: super::StreamHandles {
            router,
            cost_injection,
            partial_usage: Arc::new(InterruptedUsage {
                costs: Arc::clone(costs),
                counter: Arc::clone(&inputs.usage_counter),
            }),
            queue: Arc::clone(&inputs.worker),
            assembler: Arc::clone(&inputs.stream_assembler),
        },
        objects,
    }
}

fn toolbox(inputs: &RuntimeInputs, costs: &Arc<B068Costs>) -> OpenAiLoggingToolbox {
    OpenAiLoggingToolbox {
        chat_cost: Arc::clone(costs),
        priced_cost: Arc::clone(costs),
        prices: Arc::clone(&inputs.prices),
        builder: Arc::clone(&inputs.payload_builder),
        counter: Arc::clone(&inputs.relay_counter),
        redactor: Arc::clone(&inputs.redactor),
        log: Arc::new(TracingSink),
        debug: inputs.debug,
        globals: inputs.globals,
        decision: inputs.decision,
        identify: inputs.identify,
        clock: inputs.unix_now,
    }
}

// B3642's leaf shape over B3639's predict logger and B3605's batch service.
struct VertexLeaf {
    handler: VertexPassthroughHandler,
}
impl VertexPassthroughLeaf for VertexLeaf {
    fn vertex_passthrough_handler(
        &self,
        input: VertexPassthroughInput<'_>,
    ) -> Result<HandlerOutcome, VertexPassthroughError> {
        self.handler.vertex_passthrough_handler(input)
    }
}
