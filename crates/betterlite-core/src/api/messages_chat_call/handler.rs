use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_models::model_capability_predicates::CapabilityPredicates;

use crate::api::messages_chat_call::arguments::prepare_completion_arguments;
use crate::api::messages_chat_call::error::{ArgumentsError, MessagesChatCallError};
use crate::api::messages_chat_call::records::{
    ArgumentsInput, ChatCallOutcome, CompletionArguments, MessagesChatArguments, MessagesChatCall,
    MessagesChatDeps, MessagesChatPolicies, PreparedArguments,
};
use crate::api::messages_chat_call::seams::{ChatCompletion, InputTranslation};
use crate::api::messages_chat_output::output::MessageResponse;
use crate::api::messages_chat_prepare::inspect::{extract_proxy_metadata, has_compaction_block};
use crate::api::messages_chat_prepare::prepare::{
    ContextRequest, PolyfillDispatch, PrepareError, prepare_context_managed_request,
};
use crate::api::messages_chat_tools_schema::tools::ToolNameMapping;
use crate::api::messages_chat_transform::stream::StreamOptions;
use crate::api::messages_context_clear::result::PolyfillResult;
use crate::api::messages_thinking::bridge::local_model_name;
use crate::api::summary_execution::completion::SummaryCompletion;
use crate::meta_muse_realtime::events::text_field;

// What one entry shares with the other: the response the caller gets, or the stream it iterates.
struct Run<Ids> {
    ids: Ids,
    context: Option<PolyfillResult>,
    is_async: bool,
}

// async_anthropic_messages_handler: the proxy's router backs an absent explicit one, because this loop can carry it.
pub async fn async_messages_handler<Completion, Dispatcher, Translation, Predicates, Ids>(
    call: &mut MessagesChatCall<'_>,
    deps: &MessagesChatDeps<'_, Completion, Dispatcher>,
    translation: &Translation,
    predicates: &mut Predicates,
    ids: Ids,
) -> Result<ChatCallOutcome<Completion::Source, Ids>, MessagesChatCallError<Completion::Error>>
where
    Completion: ChatCompletion,
    Dispatcher: PolyfillDispatch,
    Translation: InputTranslation,
    Predicates: CapabilityPredicates + Send,
    Ids: IdSource,
{
    let router = call.router.or(deps.proxy_router);
    let context = prepare_context(call, deps.dispatcher, router).await?;
    execute(
        call,
        deps,
        translation,
        predicates,
        Run {
            ids,
            context,
            is_async: true,
        },
    )
    .await
}

// anthropic_messages_handler: only an explicit router, since the bridged dispatcher runs on another event loop.
pub async fn sync_messages_handler<Completion, Dispatcher, Translation, Predicates, Ids>(
    call: &mut MessagesChatCall<'_>,
    deps: &MessagesChatDeps<'_, Completion, Dispatcher>,
    translation: &Translation,
    predicates: &mut Predicates,
    ids: Ids,
) -> Result<ChatCallOutcome<Completion::Source, Ids>, MessagesChatCallError<Completion::Error>>
where
    Completion: ChatCompletion,
    Dispatcher: PolyfillDispatch,
    Translation: InputTranslation,
    Predicates: CapabilityPredicates + Send,
    Ids: IdSource,
{
    // the async bridge is skipped when neither a spec nor a client compaction block gives it work
    let context =
        if call.context_management.is_none() && !has_compaction_block(call.arguments.messages) {
            None
        } else {
            prepare_context(call, deps.dispatcher, call.router).await?
        };
    execute(
        call,
        deps,
        translation,
        predicates,
        Run {
            ids,
            context,
            is_async: false,
        },
    )
    .await
}

async fn prepare_context<Dispatcher>(
    call: &MessagesChatCall<'_>,
    dispatcher: &Dispatcher,
    router: Option<&dyn SummaryCompletion>,
) -> Result<Option<PolyfillResult>, PrepareError>
where
    Dispatcher: PolyfillDispatch,
{
    let proxy = extract_proxy_metadata(&call.extras);
    let (metadata, principal) = match proxy.as_ref() {
        Some(context) => (Some(&context.litellm_metadata), call.principal),
        None => (None, None),
    };
    prepare_context_managed_request(
        ContextRequest {
            model: call.arguments.model,
            messages: call.arguments.messages,
            tools: call.arguments.tools,
            system: call.arguments.system,
            context_management_spec: call.context_management,
            additional_drop_params: call.extras.get("additional_drop_params"),
            litellm_metadata: metadata,
            llm_router: router,
            user_api_key_auth: principal,
        },
        dispatcher,
    )
    .await
}

// The kwargs become a completion, whose answer or stream the adapter translates back to Anthropic.
async fn execute<Completion, Dispatcher, Translation, Predicates, Ids>(
    call: &mut MessagesChatCall<'_>,
    deps: &MessagesChatDeps<'_, Completion, Dispatcher>,
    translation: &Translation,
    predicates: &mut Predicates,
    run: Run<Ids>,
) -> Result<ChatCallOutcome<Completion::Source, Ids>, MessagesChatCallError<Completion::Error>>
where
    Completion: ChatCompletion,
    Dispatcher: PolyfillDispatch,
    Translation: InputTranslation,
    Predicates: CapabilityPredicates + Send,
    Ids: IdSource,
{
    let arguments = effective_arguments(call.arguments, run.context.as_ref());
    let prepared =
        prepare_arguments(call, &deps.policies, translation, predicates, arguments).await?;
    if let (Some(state), Some(update)) = (call.logging.as_deref_mut(), prepared.logging) {
        update.apply(state);
    }
    let completion = CompletionArguments {
        fields: prepared.kwargs,
    };
    if arguments.stream == Some(true) {
        return stream_outcome(call, deps, &prepared.tool_name_mapping, run, completion).await;
    }
    let message = answer(
        call,
        deps,
        &prepared.tool_name_mapping,
        run.context.as_ref(),
        completion,
    )
    .await?;
    Ok(ChatCallOutcome::Response(Box::new(message)))
}

// _prepare_completion_kwargs for the effective arguments, with the caller's raw kwargs and logging state
async fn prepare_arguments<Translation, Predicates>(
    call: &MessagesChatCall<'_>,
    policies: &MessagesChatPolicies<'_>,
    translation: &Translation,
    predicates: &mut Predicates,
    arguments: MessagesChatArguments<'_>,
) -> Result<PreparedArguments, ArgumentsError>
where
    Translation: InputTranslation,
    Predicates: CapabilityPredicates + Send,
{
    prepare_completion_arguments(
        &ArgumentsInput {
            arguments,
            extras: &call.extras,
            logging_object: call.logging.is_some(),
        },
        translation,
        policies,
        predicates,
    )
    .await
}

// the non-stream answer: one completion call, translated back to the Anthropic message
async fn answer<Completion, Dispatcher>(
    call: &MessagesChatCall<'_>,
    deps: &MessagesChatDeps<'_, Completion, Dispatcher>,
    tool_name_mapping: &ToolNameMapping,
    context: Option<&PolyfillResult>,
    completion: CompletionArguments,
) -> Result<MessageResponse, MessagesChatCallError<Completion::Error>>
where
    Completion: ChatCompletion,
{
    let record = deps
        .completion
        .complete(&completion)
        .await
        .map_err(MessagesChatCallError::Completion)?;
    let Some(message) =
        call.output
            .translate_response(&record, Some(tool_name_mapping), context)?
    else {
        return Err(MessagesChatCallError::ResponseTranslation);
    };
    Ok(message)
}

async fn stream_outcome<Completion, Dispatcher, Ids>(
    call: &mut MessagesChatCall<'_>,
    deps: &MessagesChatDeps<'_, Completion, Dispatcher>,
    tool_name_mapping: &ToolNameMapping,
    run: Run<Ids>,
    completion: CompletionArguments,
) -> Result<ChatCallOutcome<Completion::Source, Ids>, MessagesChatCallError<Completion::Error>>
where
    Completion: ChatCompletion,
    Ids: IdSource,
{
    let source = deps
        .completion
        .stream(&completion)
        .await
        .map_err(MessagesChatCallError::Completion)?;
    let model = local_model_name(
        call.arguments.model,
        text_field(call.extras.get("custom_llm_provider")),
    );
    let options = StreamOptions {
        model,
        tool_name_mapping: Some(tool_name_mapping),
        polyfill_result: run.context.as_ref(),
        logging: call.logging.as_deref_mut(),
        limits: deps.policies.settings.limits,
        is_async: run.is_async,
    };
    let Some(output) = call.output.translate_stream(source, options, run.ids) else {
        return Err(MessagesChatCallError::StreamTranslation);
    };
    Ok(ChatCallOutcome::Stream(output))
}

// polyfill_result.messages/system when preparation answered, the caller's own values otherwise, empty ones included
fn effective_arguments<'request>(
    arguments: MessagesChatArguments<'request>,
    context: Option<&'request PolyfillResult>,
) -> MessagesChatArguments<'request> {
    let Some(context) = context else {
        return arguments;
    };
    MessagesChatArguments {
        messages: &context.messages,
        system: context.system.as_ref(),
        ..arguments
    }
}
