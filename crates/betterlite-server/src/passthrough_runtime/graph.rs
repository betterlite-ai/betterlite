use super::RuntimeInputs;
use super::assembly::early_exits;
use super::cost::B068Costs;
use super::media::{tinyfish_billing, transcribe_logger};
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
use betterlite_server_passthrough::pass_through_logging::vertex_ai_live_logging::VertexAiLiveLogger;
use std::sync::Arc;

pub(super) fn assemble(inputs: RuntimeInputs) -> super::PassThroughRuntime {
    let logger = Arc::new(PassThroughEndpointLogging {
        injected_log_dispatch: None,
    });
    let costs = Arc::new(B068Costs {
        service: Arc::clone(&inputs.cost_service),
        counter: Arc::clone(&inputs.billing_counter),
    });
    let rates_prices = Arc::clone(&inputs.prices);
    let rates = Arc::new(CatalogSpeechRates {
        prices: rates_prices,
    });
    let tinyfish = Arc::new(tinyfish_billing(&inputs));
    let payload = passthrough_payload(&inputs, &costs);
    let parts = provider_leaves(&inputs, &costs, &payload, Arc::clone(&tinyfish));
    let stream = stream_parts(&inputs, &costs, &parts);
    let services = log_services(&inputs, &costs, &payload, parts);
    let dispatcher = Arc::new(ProviderLogDispatcher::new(ProviderLogHandlers::production(
        services,
    )));
    let transcribe = transcribe_logger(&inputs, Arc::clone(&rates));
    let (early_exit, assembly_calls) = early_exits(&inputs, &logger, &transcribe, tinyfish);
    let normalizer = Arc::clone(&dispatcher);
    let completion = Arc::new(PassThroughSuccessCompletion::new(
        Arc::clone(&logger),
        normalizer,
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
        assembly_calls,
        tasks: inputs.tasks,
        success: inputs.success,
        clock: inputs.clock,
        worker: inputs.worker,
        messages_worker: inputs.messages_worker,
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

// B3607's payload builder, the one cost service behind every provider that logs a payload.
fn passthrough_payload(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
) -> Arc<dyn PassthroughPayload> {
    let cost = Arc::clone(costs);
    Arc::new(ResponsePayloadBuilder::new(
        cost,
        Arc::clone(&inputs.payload_builder),
        inputs.request_headers.clone(),
        inputs.validate_end_user_id_in_db,
    ))
}

// B8611's router view and B198's ids behind both batch registries, with the managed_files hook absent.
fn batch_logging(inputs: &RuntimeInputs) -> (AnthropicBatchLogging, VertexBatchLogging) {
    let background = BackgroundTasks {
        tasks: inputs.tasks.clone(),
    };
    let ids: Arc<dyn ResponseIds> = Arc::new(RuntimeResponseIds {
        identify: inputs.identify,
    });
    let model_ids: Arc<dyn RouterModelIds> = Arc::new(RouterViewModelIds {
        views: Arc::clone(&inputs.router_views),
    });
    let anthropic = AnthropicBatchLogging::new(
        Some(Arc::clone(&model_ids)),
        None,
        Arc::clone(&ids),
        background.clone(),
    );
    let vertex = VertexBatchLogging::new(Some(model_ids), None, ids, background);
    (anthropic, vertex)
}

fn provider_leaves(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    payload: &Arc<dyn PassthroughPayload>,
    tinyfish: Arc<TinyfishRunBilling>,
) -> ProviderParts {
    let (anthropic_batch, vertex_batch) = batch_logging(inputs);
    let anthropic_cost = Arc::clone(costs);
    let predict_cost = Arc::clone(costs);
    let handler_cost = Arc::clone(costs);
    let gemini_cost = Arc::clone(costs);
    let collector_cost = Arc::clone(costs);
    let vertex = Arc::new(VertexLeaf {
        handler: VertexPassthroughHandler::new(
            VertexPredictLogger::new(predict_cost, Arc::clone(&inputs.model_cost)),
            vertex_batch,
            handler_cost,
        ),
    });
    let anthropic = Arc::new(AnthropicPassthroughLogger::new(
        anthropic_batch,
        anthropic_cost,
    ));
    let gemini = Arc::new(GeminiPassthroughLogger::new(gemini_cost));
    let vertex_stream = Arc::new(VertexStreamCollector {
        cost: collector_cost,
        counter: inputs.gemini_counter.clone(),
    });
    let openai = Arc::new(OpenAiPassthroughLogger::new(
        Arc::new(toolbox(inputs, costs)),
        Arc::clone(payload),
    ));
    ProviderParts {
        vertex,
        anthropic,
        gemini,
        vertex_stream,
        openai,
        tinyfish,
    }
}

fn log_services(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    payload: &Arc<dyn PassthroughPayload>,
    parts: ProviderParts,
) -> ProviderLogServices {
    let cohere_cost = Arc::clone(costs);
    let azure_prices = Arc::clone(&inputs.prices);
    let fal_prices = Arc::clone(&inputs.prices);
    let deepgram = Arc::clone(costs);
    let cohere_embedding = Arc::new(CohereEmbeddingLogging::new(
        cohere_cost,
        Arc::clone(&inputs.payload_builder),
        inputs.embedding_engine.clone(),
    ));
    ProviderLogServices {
        gemini: parts.gemini,
        vertex: parts.vertex,
        anthropic: parts.anthropic,
        cohere_chat: PassthroughChatLogger::new(Arc::new(CohereProvider), Arc::clone(payload)),
        cohere_embedding,
        openai: parts.openai,
        tinyfish: parts.tinyfish,
        vertex_ai_live: Arc::new(VertexAiLiveLogger::from(inputs)),
        payload_builder: Arc::clone(&inputs.payload_builder),
        model_cost: Arc::clone(&inputs.model_cost),
        azure_lookup: azure_prices,
        deepgram,
        fal_lookup: fal_prices,
        fal_queue_base: inputs.fal_queue_base.clone(),
    }
}

// The four collectors the stream router reads, each coerced once from its concrete leaf.
fn chunk_handlers(parts: &ProviderParts) -> Arc<ProviderChunkHandlers> {
    let anthropic = Arc::clone(&parts.anthropic);
    let vertex = Arc::clone(&parts.vertex_stream);
    let gemini = Arc::clone(&parts.gemini);
    let openai = Arc::clone(&parts.openai);
    Arc::new(ProviderChunkHandlers {
        anthropic,
        vertex,
        gemini,
        openai,
    })
}

fn stream_parts(
    inputs: &RuntimeInputs,
    costs: &Arc<B068Costs>,
    parts: &ProviderParts,
) -> StreamParts {
    let handlers = chunk_handlers(parts);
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
    let interrupted_cost = Arc::clone(costs);
    let queue = Arc::clone(&inputs.worker);
    StreamParts {
        handlers,
        streaming: super::StreamHandles {
            router,
            cost_injection,
            partial_usage: Arc::new(InterruptedUsage {
                costs: interrupted_cost,
                counter: Arc::clone(&inputs.usage_counter),
            }),
            queue,
            assembler: Arc::clone(&inputs.stream_assembler),
        },
        objects,
    }
}

fn toolbox(inputs: &RuntimeInputs, costs: &Arc<B068Costs>) -> OpenAiLoggingToolbox {
    let chat_cost = Arc::clone(costs);
    let priced_cost = Arc::clone(costs);
    let prices = Arc::clone(&inputs.prices);
    OpenAiLoggingToolbox {
        chat_cost,
        priced_cost,
        prices,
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
