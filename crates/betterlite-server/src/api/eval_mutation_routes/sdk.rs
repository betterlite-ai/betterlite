use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_create_list::DEFAULT_EVALS_PROVIDER;
use betterlite_core::api::eval_create_list::call::EvalsCallParams;
use betterlite_core::api::eval_create_list::handler::BaseLlmHttpHandler;
use betterlite_core::api::eval_get_update::call::{EvalUpdate, UpdateEvalCall};
use betterlite_core::api::eval_get_update::service::EvalsGetUpdateService;
use betterlite_core::api::eval_lifecycle::{
    EvalLifecycleCall, EvalLifecycleConfigLookup, EvalLifecycleDeps, EvalLifecycles,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::evals::openai::OpenAiEvalsConfig;
use betterlite_openai::evals::types::{CancelEvalResponse, DeleteEvalResponse, Eval};
use betterlite_openai::openai_base_config::{Headers, Object};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{Failure, Mutation, Services};

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Reply {
    Updated(Box<Eval>),
    Deleted(DeleteEvalResponse),
    Cancelled(CancelEvalResponse),
}

#[derive(Deserialize)]
struct Arguments {
    eval_id: String,
    custom_llm_provider: Option<String>,
    timeout: Option<f64>,
    extra_headers: Option<Headers>,
    #[serde(flatten)]
    fields: Object,
}

type Keywords = IndexMap<String, Field>;

#[derive(Deserialize)]
struct Changes {
    name: Option<String>,
    metadata: Option<Keywords>,
    extra_body: Option<Keywords>,
    extra_query: Option<Keywords>,
    #[serde(flatten)]
    kwargs: Keywords,
}

#[derive(Deserialize)]
struct Lifecycle {
    extra_query: Option<Object>,
    #[serde(flatten)]
    kwargs: Keywords,
}

impl EvalLifecycleConfigLookup for Services {
    type Config = OpenAiEvalsConfig;

    fn eval_config(&self, provider: &str) -> Option<Self::Config> {
        let config = &self.configs.openai;
        (provider == DEFAULT_EVALS_PROVIDER).then(|| OpenAiEvalsConfig {
            api_key: config.api_key.clone(),
            openai_key: config.openai_key.clone(),
            env_api_key: config.env_api_key.clone(),
        })
    }
}

enum Action {
    Delete,
    Cancel,
}

impl Services {
    pub(super) async fn invoke(
        &self,
        operation: Mutation,
        prepared: Object,
        logging: &mut LoggingState,
    ) -> Result<Reply, Failure> {
        let args: Arguments = serde_path_to_error::deserialize(JsonValue::Object(prepared))?;
        let timeout = args.timeout.map(Duration::try_from_secs_f64).transpose()?;
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.server.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: self.server.virtual_key_auth.clock.now().fixed_offset(),
        };
        let context = LogContext {
            state: logging,
            env: &env,
        };
        match operation {
            Mutation::Update => self.update(args, context, timeout).await,
            Mutation::Delete => self.lifecycle(args, context, timeout, Action::Delete).await,
            Mutation::Cancel => self.lifecycle(args, context, timeout, Action::Cancel).await,
        }
    }

    async fn update(
        &self,
        args: Arguments,
        context: LogContext<'_, '_>,
        timeout: Option<Duration>,
    ) -> Result<Reply, Failure> {
        let changes: Changes = serde_path_to_error::deserialize(JsonValue::Object(args.fields))?;
        let call = UpdateEvalCall {
            eval_id: &args.eval_id,
            name: changes.name.as_deref(),
            metadata: changes.metadata.as_ref(),
            extra_body: &changes.extra_body.unwrap_or_default(),
            params: EvalsCallParams {
                custom_llm_provider: args.custom_llm_provider.as_deref(),
                timeout,
                extra_headers: args.extra_headers.as_ref(),
                extra_query: &changes.extra_query.unwrap_or_default(),
                kwargs: &changes.kwargs,
            },
        };
        let service = EvalsGetUpdateService {
            handler: &BaseLlmHttpHandler,
            configs: &self.configs,
            client: &self.server.shared.client,
            core: &self.core,
            redactor: context.env.redactor,
        };
        let update = EvalUpdate {
            call: &call,
            logging: context.state,
            env: context.env,
        };
        let eval = service.aupdate_eval(update).await.map_err(Box::new)?;
        Ok(Reply::Updated(Box::new(eval)))
    }

    async fn lifecycle(
        &self,
        args: Arguments,
        mut context: LogContext<'_, '_>,
        timeout: Option<Duration>,
        action: Action,
    ) -> Result<Reply, Failure> {
        let fields: Lifecycle = serde_path_to_error::deserialize(JsonValue::Object(args.fields))?;
        let call = EvalLifecycleCall {
            eval_id: &args.eval_id,
            custom_llm_provider: args.custom_llm_provider.as_deref(),
            extra_headers: args.extra_headers.as_ref(),
            extra_query: fields.extra_query.as_ref(),
            timeout,
            kwargs: &fields.kwargs,
        };
        let deps = EvalLifecycleDeps {
            configs: self,
            client: &self.server.shared.client,
            redactor: context.env.redactor,
            request_timeout: Duration::try_from_secs_f64(self.core.request_timeout_seconds)?,
        };
        let mut service = EvalLifecycles {
            deps: &deps,
            log: &mut context,
        };
        match action {
            Action::Delete => Ok(Reply::Deleted(
                service.adelete_eval(&call).await.map_err(Box::new)?,
            )),
            Action::Cancel => Ok(Reply::Cancelled(
                service.acancel_eval(&call).await.map_err(Box::new)?,
            )),
        }
    }
}
