use crate::call_ports::support::text_of;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::metadata::include_fallback_errors;
use betterlite_router::search_tool_routing::attempt::select_attempt;
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::ports::{Answer, Executor, Search};
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_completion::types::FallbackRun;
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use secrecy::ExposeSecret as _;
use std::sync::Arc;

pub(super) struct SearchAdapter {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) settings: Arc<RouterSettings>,
    pub(super) fallbacks: Arc<dyn GenericFallbacks>,
}

struct ToolCall {
    source: Arc<dyn RouterSource>,
    executor: Executor,
}

#[async_trait]
impl Search for SearchAdapter {
    async fn search(&self, request: GenericRequest, executor: Executor) -> Answer {
        let mut args = request.args;
        let name = if args.contains_key("search_tool_name") {
            "search_tool_name"
        } else {
            "model"
        };
        let tool = text_of(&args, name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                GenericError::from(plain_error(
                    &SearchToolRoutingError::NameRequired.to_string(),
                ))
            })?
            .to_owned();
        args.insert("model".to_owned(), Json::Text(tool.clone()));
        self.fallbacks
            .update(&tool, &mut args, "litellm_metadata")
            .map_err(|error| GenericError::from(error.class))?;
        let run = self.fallback_run(args);
        let attempt = ToolCall {
            source: Arc::clone(&self.source),
            executor,
        };
        self.fallbacks.run(Box::new(run), Arc::new(attempt)).await
    }
}

#[async_trait]
impl GenericAttempt for ToolCall {
    async fn call(&self, mut request: RequestMap) -> Answer {
        let router = self.source.current()?;
        let mut random = StdRng::try_from_rng(&mut SysRng)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let Some(Json::Text(model)) = request.shift_remove("model") else {
            return Err(GenericError::from(plain_error("missing search model")));
        };
        let picked = select_attempt(&router.search_tools, &model, &request, &mut random)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let mut args = picked.params;
        args.insert(
            "search_provider".to_owned(),
            Json::Text(picked.search_provider),
        );
        if let Some(base) = picked.api_base {
            args.insert("api_base".to_owned(), Json::Text(base));
        }
        if let Some(key) = picked.api_key {
            args.insert(
                "api_key".to_owned(),
                Json::Text(key.expose_secret().to_owned()),
            );
        }
        self.executor
            .call(GenericRequest {
                call_type: "asearch".to_owned(),
                args,
            })
            .await
    }
}

impl SearchAdapter {
    fn fallback_run(&self, args: RequestMap) -> FallbackRun {
        let chain = |key: &str, default: &Json| args.get(key).unwrap_or(default).clone();
        FallbackRun {
            fallbacks: chain("fallbacks", &self.settings.fallbacks),
            context_window_fallbacks: chain(
                "context_window_fallbacks",
                &self.settings.context_window_fallbacks,
            ),
            content_policy_fallbacks: chain(
                "content_policy_fallbacks",
                &self.settings.content_policy_fallbacks,
            ),
            include_fallback_errors: include_fallback_errors(&args),
            request: args,
        }
    }
}
