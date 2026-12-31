use std::cell::Cell;
use std::sync::{Arc, OnceLock};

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
use serde_json::Number;

use super::{SdkHooks, continuation::Direct};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::state::ServerState;

// Only the next gateway entry inherits this list. An advisor subcall takes its own snapshot.
tokio::task_local! { pub(super) static ENTRY: Cell<Option<SdkHooks>>; }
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
            if let Some(name) = request.provider {
                let provider = Json::Text(name.to_owned());
                fields.insert("custom_llm_provider".to_owned(), provider);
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
        let tokens = Json::Number(Number::from(request.max_tokens));
        let mut fields = RequestMap::from([("max_tokens".to_owned(), tokens)]);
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
    let mut inner = hooks.clone();
    inner.deployment.clear();
    inner.pre_request.push(Arc::<Observed>::clone(&observed));
    inner.search.push(Arc::<Observed>::clone(&observed));
    let data = converted(&*args).map_err(|class| class_failure(&class))?;
    let projection;
    let (dispatch, logging): (&dyn MessagesDispatch, _) = if let Some(port) = native {
        (port.dispatch, port.logging.clone())
    } else {
        let project: Arc<dyn MessagesInterceptor> = Arc::new(Project);
        let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
        projection = GatewayMessagesDispatch::new(state, Arc::from([project]), clock);
        (&projection, None)
    };
    let call = dispatch.dispatch(data, logging);
    let answer = ENTRY.scope(Cell::new(Some(inner)), call).await?;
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
