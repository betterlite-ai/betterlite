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

    fn params<'call>(&'call self, kwargs: &'call JsonObject) -> EvalsCallParams<'call> {
        EvalsCallParams {
            extra_headers: self.headers.as_ref(),
            extra_query: &self.query,
            timeout: self.timeout,
            custom_llm_provider: self.provider.as_deref(),
            kwargs,
        }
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
    fn collection(&self) -> EvalsCreateListService<'_, BaseLlmHttpHandler, EvalsConfigs> {
        EvalsCreateListService {
            handler: &BASE_LLM_HTTP_HANDLER,
            configs: &self.configs,
            client: &self.server.shared.client,
            core: &self.core,
            redactor: &self.server.executor.redactor,
        }
    }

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
        let invocation = Invocation {
            options,
            env: &env,
            logging,
            routes: self,
        };
        match operation {
            Operation::Create => invocation.create(data).await,
            Operation::List => invocation.list(data).await,
            Operation::Get => invocation.get(data).await,
        }
    }
}

struct Invocation<'call, 'env> {
    options: Options,
    env: &'call PrePostEnv<'env>,
    logging: &'call mut LoggingState,
    routes: &'call Routes,
}

impl Invocation<'_, '_> {
    async fn create(self, mut data: Object) -> Result<JsonValue, CallError> {
        let data_source_config = take(&mut data, "data_source_config")?;
        let testing_criteria = take(&mut data, "testing_criteria")?;
        let name: Option<String> = take(&mut data, "name")?;
        let metadata: Option<JsonObject> = take(&mut data, "metadata")?;
        let extra_body = take::<Option<JsonObject>>(&mut data, "extra_body")?.unwrap_or_default();
        let kwargs = serde_json::from_value(JsonValue::Object(data))?;
        let call = CreateEvalCall {
            data_source_config,
            testing_criteria,
            name: name.as_deref(),
            metadata: metadata.as_ref(),
            extra_body: &extra_body,
            params: self.options.params(&kwargs),
        };
        let creation = EvalCreation {
            call: &call,
            logging: self.logging,
            env: self.env,
        };
        let eval = self
            .routes
            .collection()
            .acreate_eval(creation)
            .await
            .map_err(Box::new)?;
        Ok(serde_json::to_value(eval)?)
    }

    async fn list(self, mut data: Object) -> Result<JsonValue, CallError> {
        let after: Option<String> = take(&mut data, "after")?;
        let before: Option<String> = take(&mut data, "before")?;
        let limit = take(&mut data, "limit")?;
        let order = take(&mut data, "order")?;
        let order_by = take(&mut data, "order_by")?;
        let kwargs = serde_json::from_value(JsonValue::Object(data))?;
        let call = ListEvalsCall {
            limit,
            after: after.as_deref(),
            before: before.as_deref(),
            order,
            order_by,
            params: self.options.params(&kwargs),
        };
        let listing = EvalListing {
            call: &call,
            logging: self.logging,
            env: self.env,
        };
        let page = self
            .routes
            .collection()
            .alist_evals(listing)
            .await
            .map_err(Box::new)?;
        Ok(serde_json::to_value(page)?)
    }

    async fn get(self, mut data: Object) -> Result<JsonValue, CallError> {
        let eval_id: String = take(&mut data, "eval_id")?;
        let kwargs = serde_json::from_value(JsonValue::Object(data))?;
        let call = GetEvalCall {
            eval_id: &eval_id,
            params: self.options.params(&kwargs),
        };
        let service = EvalsGetUpdateService {
            handler: &BASE_LLM_HTTP_HANDLER,
            configs: &self.routes.configs,
            client: &self.routes.server.shared.client,
            core: &self.routes.core,
            redactor: &self.routes.server.executor.redactor,
        };
        let retrieval = EvalRetrieval {
            call: &call,
            logging: self.logging,
            env: self.env,
        };
        let eval = service.aget_eval(retrieval).await.map_err(Box::new)?;
        Ok(serde_json::to_value(eval)?)
    }
}
