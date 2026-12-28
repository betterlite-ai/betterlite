mod tests;

use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::super::access::SearchTargets;
use super::super::pipeline::SearchSteps;
use super::super::refusal;
use super::{ToolProvider, grant_failure};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_router::handle::RouterHandle;

pub(super) async fn search(
    steps: &SearchSteps,
    config: Json,
    mut args: RequestMap,
    key: &UserAPIKeyAuth,
) -> Result<Json, ProxyHookError> {
    let user = steps.users.build_for_call(config).await.map_err(refusal)?;
    let caller = Arc::new(key.clone());
    // factory_function binds these separately and the search adapter receives only kwargs.
    args.shift_remove("custom_llm_provider");
    args.shift_remove("client");
    let executor = Arc::new(SearchHops::new(
        steps,
        &user.router,
        &args,
        Arc::clone(&caller),
    )?);
    let request = GenericRequest {
        call_type: "asearch".to_owned(),
        args,
        caller: Some(caller),
        logging: None,
    };
    let outcome = user
        .calls
        .call_types
        .search
        .search(request, Arc::<SearchHops>::clone(&executor))
        .await
        .map_err(|error| steps.failure(&executor.exhausted(error.class())))?;
    let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
        return Err(ProxyHookError::Other("expected a search object".to_owned()));
    };
    fields.shift_remove("_hidden_params");
    Ok(Json::Object(fields))
}

// The adapter keeps selection failures unclassified for retries and passes only their text to the route.
fn selection_failure(class: &ErrorClass) -> bool {
    let ErrorClass::Unclassified(context) = class else {
        return false;
    };
    let message = &context.message;
    let missing = message.starts_with("Search tool '")
        && message.ends_with("' not found in router.search_tools");
    let provider = message
        .starts_with("search_provider not found in litellm_params for search tool '")
        && message.ends_with('\'');
    missing || provider
}

#[derive(Default)]
enum Primary {
    #[default]
    Pending,
    SelectionFailed,
    AttemptFailed(ErrorClass),
}

struct SearchHops {
    provider: ToolProvider,
    targets: SearchTargets,
    name: Option<String>,
    depth: Option<Json>,
    primary: Mutex<Primary>,
}

impl SearchHops {
    fn new(
        steps: &SearchSteps,
        user: &RouterHandle,
        args: &RequestMap,
        caller: Arc<UserAPIKeyAuth>,
    ) -> Result<Self, ProxyHookError> {
        let router = user
            .get()
            .ok_or_else(|| ProxyHookError::Other("missing user router".to_owned()))?;
        let name = match args.get("search_tool_name").or_else(|| args.get("model")) {
            Some(Json::Text(name)) => Some(name.clone()),
            None | Some(_) => None,
        };
        let provider = ToolProvider {
            authorized: name
                .as_ref()
                .filter(|_| args.contains_key("search_tool_name"))
                .cloned(),
            teams: Arc::clone(&steps.teams),
            caller,
            client: Arc::clone(&steps.client),
        };
        let depth = args
            .get("fallback_depth")
            .filter(|value| !matches!(value, Json::Null))
            .cloned();
        Ok(Self {
            provider,
            targets: SearchTargets::bind(&router.search_tools),
            name,
            depth,
            primary: Mutex::default(),
        })
    }

    // A parameterized fallback can reuse the same name. Only retries at the initial depth replace the error.
    fn record(&self, depth: Option<&Json>, class: &ErrorClass, allowed: bool) {
        let mut primary = self.primary.lock().unwrap_or_else(PoisonError::into_inner);
        if depth == self.depth.as_ref() {
            *primary = Primary::AttemptFailed(class.clone());
        } else if allowed && matches!(*primary, Primary::Pending) {
            *primary = Primary::SelectionFailed;
        }
    }

    // The adapter returns the last failed hop, but LiteLLM raises the failure that triggered fallbacks.
    fn exhausted(&self, last: ErrorClass) -> ErrorClass {
        let primary = mem::take(&mut *self.primary.lock().unwrap_or_else(PoisonError::into_inner));
        match primary {
            Primary::AttemptFailed(class) => return class,
            Primary::Pending if !selection_failure(&last) => return last,
            Primary::Pending | Primary::SelectionFailed => {}
        }
        let Some(reason) = self
            .name
            .as_deref()
            .and_then(|name| self.targets.selection_error(name))
        else {
            return last;
        };
        let details = ResponseDetails::for_provider(reason.to_string(), None, "");
        ErrorClass::BadRequest(Box::new(details))
    }
}

#[async_trait]
impl GenericCallExecutor for SearchHops {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let name = self.targets.current_tool(&mut request.args)?;
        let depth = request.args.shift_remove("fallback_depth");
        let grant = self.provider.check_target(name).await;
        let allowed = grant.is_ok();
        let result = match grant {
            Ok(()) => self.provider.client.selected(request.args).await,
            Err(error) => Err(grant_failure(error)),
        };
        let body = result
            .inspect_err(|error| self.record(depth.as_ref(), &error.class, allowed))
            .map_err(|error| error.class)?;
        Ok(GenericOutcome::Json(body))
    }
}
