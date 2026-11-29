use std::sync::Arc;
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::acompletion::attempt_request;
use super::mirror::silent_mirrors;
use super::support::{
    AttemptContext, ClientKind, content_policy_error, finish_arguments, initial_hidden_params,
    prepare_call, provider_name, text_field,
};
use super::types::{RouterError, Selection, SyncAnswer, SyncAttempt, SyncChunkStream};
use super::{RouterCompletion, SYNC_ATTEMPT};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};

// Router._completion as B310's blocking retry loop calls it.
pub(crate) struct RouterSyncAttempt(pub(crate) RouterCompletion);

#[async_trait]
impl SyncAttempt for RouterSyncAttempt {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        self.0.completion_attempt(request).await
    }
}

impl RouterCompletion {
    // Router.completion: no priority, no prompt management, no compaction and no service timing.
    pub async fn completion(&self, mut request: RequestMap) -> Result<SyncAnswer, RouterError> {
        let model = prepare_call(&mut request, SYNC_ATTEMPT)?;
        self.parts.fallbacks.update(&model, &mut request)?;
        self.run_sync_fallbacks(request).await
    }

    async fn run_sync_fallbacks(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        let attempt: Arc<dyn SyncAttempt> = Arc::new(RouterSyncAttempt(self.clone()));
        let run = self.fallback_run(request);
        self.parts.fallbacks.run_sync(Box::new(run), attempt).await
    }

    // Router._completion: one blocking attempt, from the sync deployment pick to the stream wrapper.
    pub async fn completion_attempt(
        &self,
        mut request: RequestMap,
    ) -> Result<SyncAnswer, RouterError> {
        let parts = self.parts.as_ref();
        let (group, messages, stream_request, specific) = attempt_request(&mut request)?;
        let selection = Selection(&group, &messages, specific.as_deref(), &request);
        let deployment = parts.routing.select_sync(&selection).await?;
        parts
            .reasoning
            .drop_effort(&deployment, &group, &mut request);
        let mut context = AttemptContext {
            group,
            messages,
            stream_request,
            deployment,
            request,
            model_name: None,
        };
        match self.run_sync_attempt(&mut context).await {
            Ok(answer) => Ok(answer),
            Err(mut error) => {
                parts
                    .stamps
                    .stamp(&mut error, &context.deployment, &context.request);
                Err(error)
            }
        }
    }

    // _completion's steps after the pick; it touches no counter, no service hook and no compaction.
    async fn run_sync_attempt(
        &self,
        context: &mut AttemptContext,
    ) -> Result<SyncAnswer, RouterError> {
        let parts = self.parts.as_ref();
        let arguments = self.sync_arguments(context).await?;
        let outcome = parts
            .sync_target
            .call(arguments, None)
            .await
            .map_err(RouterError::from)?;
        let model_name = context.model_name.clone().unwrap_or_default();
        match outcome {
            CallOutcome::Response(response) => {
                if parts
                    .routing
                    .blocks(&context.group, &response, &context.request)
                {
                    return Err(content_policy_error(&context.group));
                }
                Ok(SyncAnswer::Response(Box::new(response)))
            }
            CallOutcome::ChatStream(stream) => {
                let hidden = initial_hidden_params(&context.deployment);
                let provider = provider_name(&context.deployment.litellm_params, &model_name);
                let source = buffered_source(stream, model_name, provider, hidden);
                let fallback = self.completion_stream_fallback(
                    source,
                    context.stream_request.clone(),
                    context.messages.clone(),
                );
                Ok(SyncAnswer::Stream(Box::new(fallback)))
            }
            CallOutcome::ResponsesStream(body) => Ok(SyncAnswer::Response(Box::new(body))),
        }
    }

    // litellm_params, the mirrors, the kwargs update, the gated pre-call checks and the final arguments.
    async fn sync_arguments(
        &self,
        context: &mut AttemptContext,
    ) -> Result<RequestMap, RouterError> {
        let parts = self.parts.as_ref();
        let mut params = parts
            .reasoning
            .params(&context.deployment, &context.request);
        self.start_sync_mirrors(&mut params, context)?;
        let model_name = text_field(&params, "model")?.to_owned();
        context.model_name = Some(model_name);
        let cache = self.settings.cache_responses;
        let arguments = finish_arguments(
            &mut params,
            parts.clients.as_ref(),
            context,
            ClientKind::Sync,
            cache,
        )?;
        let routing = parts.routing.as_ref();
        if routing.model_names_contains(&context.group) || !routing.has_model_id(&context.group) {
            routing
                .check_sync(&context.deployment, &context.request)
                .await?;
        }
        Ok(arguments)
    }

    fn start_sync_mirrors(
        &self,
        params: &mut JsonObject,
        context: &AttemptContext,
    ) -> Result<(), RouterError> {
        for invocation in silent_mirrors(self, params, &context.messages, &context.request)? {
            let _mirror = self.parts.silent.start_blocking(invocation);
        }
        Ok(())
    }
}

// _completion's buffered CustomStreamWrapper: the chunks the sync target read, with the wrapper's identity.
struct BufferedSource {
    items: IntoIter<Json>,
    model: String,
    provider: Option<String>,
    hidden_params: JsonObject,
}

pub(super) fn buffered_source(
    stream: ChatStream,
    model: String,
    provider: Option<String>,
    hidden_params: JsonObject,
) -> Box<dyn SyncChunkStream> {
    let items = match stream.model_response {
        Json::List(chunks) => chunks,
        single @ (Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::Object(_)) => vec![single],
    };
    Box::new(BufferedSource {
        items: items.into_iter(),
        model,
        provider,
        hidden_params,
    })
}

impl SyncChunkStream for BufferedSource {
    fn next_chunk(&mut self) -> Option<Result<Json, RouterError>> {
        self.items.next().map(Ok)
    }

    fn close(&mut self) {
        self.items = Vec::new().into_iter();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden_params.clone()
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }
}
