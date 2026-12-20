use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_create_list::call::{
    CreateEvalCall, EvalCreation, EvalListing, EvalsCallParams, ListEvalsCall,
};
use betterlite_core::api::eval_create_list::config::EvalsConfigs;
use betterlite_core::api::eval_create_list::handler::{BASE_LLM_HTTP_HANDLER, BaseLlmHttpHandler};
use betterlite_core::api::eval_create_list::service::EvalsCreateListService;
use betterlite_core::api::eval_get_update::call::{EvalRetrieval, GetEvalCall};
use betterlite_core::api::eval_get_update::service::EvalsGetUpdateService;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::evals::types::{DataSourceConfig, GraderConfig, ListEvalsParams};
use betterlite_openai::openai_base_config::{Headers, Object};
use serde::de::DeserializeOwned;

use super::failure::CallError;
use super::{Operation, Routes};

struct Options {
    headers: Option<Headers>,
    query: JsonObject,
    provider: Option<String>,
    timeout: Option<Duration>,
}

impl Options {
    fn extract(data: &mut Object) -> Result<Self, CallError> {
        let seconds: Option<f64> = take(data, "timeout")?;
        Ok(Self {
            headers: take(data, "extra_headers")?,
            query: take::<Option<JsonObject>>(data, "extra_query")?.unwrap_or_default(),
            provider: take(data, "custom_llm_provider")?,
            timeout: seconds.map(Duration::try_from_secs_f64).transpose()?,
        })
    }
}

struct Creation {
    data_source_config: DataSourceConfig,
    testing_criteria: Vec<GraderConfig>,
    name: Option<String>,
    metadata: Option<JsonObject>,
    extra_body: JsonObject,
}

enum Arguments {
    Create(Box<Creation>),
    List(ListEvalsParams),
    Get(String),
}

impl Arguments {
    fn extract(operation: Operation, data: &mut Object) -> Result<Self, CallError> {
        let arguments = match operation {
            Operation::Create => Self::Create(Box::new(Creation {
                data_source_config: take(data, "data_source_config")?,
                testing_criteria: take(data, "testing_criteria")?,
                name: take(data, "name")?,
                metadata: take(data, "metadata")?,
                extra_body: take::<Option<JsonObject>>(data, "extra_body")?.unwrap_or_default(),
            })),
            Operation::List => Self::List(ListEvalsParams {
                after: take(data, "after")?,
                before: take(data, "before")?,
                limit: take(data, "limit")?,
                order: take(data, "order")?,
                order_by: take(data, "order_by")?,
            }),
            Operation::Get => Self::Get(take(data, "eval_id")?),
        };
        Ok(arguments)
    }
}

fn take<T>(data: &mut Object, name: &'static str) -> Result<T, CallError>
where
    T: DeserializeOwned,
{
    serde_json::from_value(data.remove(name).unwrap_or(JsonValue::Null))
        .map_err(|source| CallError::Field { name, source })
}

impl Routes {
    pub(super) async fn invoke(
        &self,
        operation: Operation,
        mut data: Object,
        logging: &mut LoggingState,
    ) -> Result<JsonValue, CallError> {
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
        let options = Options::extract(&mut data)?;
        let arguments = Arguments::extract(operation, &mut data)?;
        let kwargs = serde_json::from_value(JsonValue::Object(data))?;
        let params = EvalsCallParams {
            extra_headers: options.headers.as_ref(),
            extra_query: &options.query,
            timeout: options.timeout,
            custom_llm_provider: options.provider.as_deref(),
            kwargs: &kwargs,
        };
        self.dispatch(arguments, params, logging, &env).await
    }

    fn collection(&self) -> EvalsCreateListService<'_, BaseLlmHttpHandler, EvalsConfigs> {
        EvalsCreateListService {
            handler: &BASE_LLM_HTTP_HANDLER,
            configs: &self.configs,
            client: &self.server.shared.client,
            core: &self.core,
            redactor: &self.server.executor.redactor,
        }
    }

    async fn dispatch(
        &self,
        arguments: Arguments,
        params: EvalsCallParams<'_>,
        logging: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<JsonValue, CallError> {
        let service = self.collection();
        match arguments {
            Arguments::Create(fields) => {
                let call = CreateEvalCall {
                    data_source_config: fields.data_source_config,
                    testing_criteria: fields.testing_criteria,
                    name: fields.name.as_deref(),
                    metadata: fields.metadata.as_ref(),
                    extra_body: &fields.extra_body,
                    params,
                };
                let creation = EvalCreation {
                    call: &call,
                    logging,
                    env,
                };
                let eval = service.acreate_eval(creation).await.map_err(Box::new)?;
                Ok(serde_json::to_value(eval)?)
            }
            Arguments::List(page) => {
                let call = ListEvalsCall {
                    limit: page.limit,
                    after: page.after.as_deref(),
                    before: page.before.as_deref(),
                    order: page.order,
                    order_by: page.order_by,
                    params,
                };
                let listing = EvalListing {
                    call: &call,
                    logging,
                    env,
                };
                let result = service.alist_evals(listing).await.map_err(Box::new)?;
                Ok(serde_json::to_value(result)?)
            }
            Arguments::Get(id) => self.retrieve(&id, params, logging, env).await,
        }
    }

    async fn retrieve(
        &self,
        eval_id: &str,
        params: EvalsCallParams<'_>,
        logging: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<JsonValue, CallError> {
        let service = EvalsGetUpdateService {
            handler: &BASE_LLM_HTTP_HANDLER,
            configs: &self.configs,
            client: &self.server.shared.client,
            core: &self.core,
            redactor: &self.server.executor.redactor,
        };
        let call = GetEvalCall { eval_id, params };
        let retrieval = EvalRetrieval {
            call: &call,
            logging,
            env,
        };
        let eval = service.aget_eval(retrieval).await.map_err(Box::new)?;
        Ok(serde_json::to_value(eval)?)
    }
}
