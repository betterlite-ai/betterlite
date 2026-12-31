use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::{
    entry::MessagesEntryResult as Answer,
    error::MessagesExecuteError as Error,
    seams::{
        InterceptorRequest, MessagesInterceptor, PreRequestHook, SearchRequest, SearchShortCircuit,
        advisor_requested,
    },
};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::Number;

use super::{SdkHooks, continuation::Direct};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::{
    MessagesCallError,
    outcome::{MessagesDispatch, MessagesOutcome},
};
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::state::ServerState;

// Only the next gateway entry inherits this list. An advisor subcall takes its own snapshot.
struct Entry(Mutex<Option<SdkHooks>>);
pub(super) fn inherited() -> Option<SdkHooks> {
    let context = Context::current();
    let pending = &context.get::<Entry>()?.0;
    pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

// Record the last hook map, then the named arguments B1118 settled. A search hit never reaches the second port.
struct Observed {
    native: bool,
    map: OnceLock<RequestMap>,
    sent: OnceLock<RequestMap>,
}
#[async_trait]
impl PreRequestHook for Observed {
    fn callback_name(&self) -> &str {
        "dispatch"
    }
    async fn pre_request(
        &self,
        _model: &str,
        _messages: &[Json],
        kwargs: &mut RequestMap,
    ) -> Result<Option<RequestMap>, Error> {
        self.map.get_or_init(|| kwargs.clone());
        Ok(None)
    }
}
#[async_trait]
impl SearchShortCircuit for Observed {
    fn callback_name(&self) -> &str {
        "dispatch"
    }
    async fn try_short_circuit_search(
        &self,
        request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, Error> {
        if !self.native || !advisor_requested(request.tools, request.provider) {
            let mut fields = self.map.get().cloned().unwrap_or_default();
            fields.shift_remove("litellm_params");
            fields.extend(request.kwargs.clone());
            fields.insert("messages".to_owned(), Json::List(request.messages.to_vec()));
            if let Some(tools) = request.tools {
                fields.insert("tools".to_owned(), Json::List(tools.to_vec()));
            }
            if let Some(name) = request.provider {
                fields.insert(
                    "custom_llm_provider".to_owned(),
                    Json::Text(name.to_owned()),
                );
            }
            self.sent.get_or_init(|| fields);
        }
        Ok(None)
    }
}

// Router and registry transports own the send. Return the named inputs to them at the gateway interceptor boundary.
struct Project;
#[async_trait]
impl MessagesInterceptor for Project {
    fn can_handle(&self, _tools: Option<&[Json]>, _provider: Option<&str>) -> bool {
        true
    }
    async fn handle(&self, request: &InterceptorRequest<'_>) -> Result<Answer, Error> {
        let mut fields = RequestMap::new();
        fields.insert(
            "max_tokens".to_owned(),
            Json::Number(Number::from(request.max_tokens)),
        );
        if let Some(system) = request.system {
            fields.insert("system".to_owned(), system.clone());
        }
        Ok(Answer::Response(Json::Object(fields)))
    }
}

pub(super) enum EntryResult {
    Returned(MessagesOutcome),
    Native(MessagesOutcome),
    Prepared,
}
pub(super) async fn run(
    hooks: &SdkHooks,
    state: &ServerState,
    args: &mut RequestMap,
    native: Option<&Direct<'_>>,
) -> Result<EntryResult, MessagesCallError> {
    let observed = Arc::new(Observed {
        native: native.is_some(),
        map: OnceLock::new(),
        sent: OnceLock::new(),
    });
    let context = entry_context(hooks, &observed);
    let data = converted(&*args).map_err(|class| class_failure(&class))?;
    let projection;
    let (dispatch, logging): (&dyn MessagesDispatch, _) = if let Some(port) = native {
        (port.dispatch, port.logging.clone())
    } else {
        let project: Arc<dyn MessagesInterceptor> = Arc::new(Project);
        projection = GatewayMessagesDispatch::new(
            state,
            Arc::from([project]),
            Arc::new(|| chrono::Utc::now().fixed_offset()),
        );
        (&projection, None)
    };
    let answer = dispatch
        .dispatch(data, logging)
        .with_context(context)
        .await?;
    let Some(fields) = observed.sent.get() else {
        return Ok(EntryResult::Returned(answer));
    };
    args.extend(fields.clone());
    if native.is_none()
        && let MessagesOutcome::Message { body, .. } = answer
    {
        args.extend(converted::<_, RequestMap>(body).map_err(|class| class_failure(&class))?);
        return Ok(EntryResult::Prepared);
    }
    Ok(EntryResult::Native(answer))
}

fn entry_context(hooks: &SdkHooks, observed: &Arc<Observed>) -> Context {
    let mut inner = hooks.clone();
    inner.deployment.clear();
    inner.pre_request.push(Arc::<Observed>::clone(observed));
    inner.search.push(Arc::<Observed>::clone(observed));
    Context::current_with_value(Entry(Mutex::new(Some(inner))))
}
