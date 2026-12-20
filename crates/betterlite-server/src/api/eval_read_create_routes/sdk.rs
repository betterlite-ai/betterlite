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
use betterlite_openai::evals::types::{DataSourceConfig, EvalOrder, EvalOrderBy, GraderConfig};
use betterlite_openai::openai_base_config::{Headers, Object};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_path_to_error::Segment;
use serde_with::{DefaultOnNull, serde_as};

use super::failure::CallError;
use super::{Operation, Routes};

#[serde_as]
#[derive(Deserialize)]
struct Creation {
    data_source_config: Option<DataSourceConfig>,
    testing_criteria: Option<Vec<GraderConfig>>,
    name: Option<String>,
    metadata: Option<JsonObject>,
    #[serde_as(as = "DefaultOnNull")]
    #[serde(default)]
    extra_body: JsonObject,
    extra_headers: Option<Headers>,
    #[serde_as(as = "DefaultOnNull")]
    #[serde(default)]
    extra_query: JsonObject,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

#[serde_as]
#[derive(Deserialize)]
struct Listing {
    limit: Option<i64>,
    after: Option<String>,
    before: Option<String>,
    order: Option<EvalOrder>,
    order_by: Option<EvalOrderBy>,
    extra_headers: Option<Headers>,
    #[serde_as(as = "DefaultOnNull")]
    #[serde(default)]
    extra_query: JsonObject,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

#[serde_as]
#[derive(Deserialize)]
struct Retrieval {
    eval_id: String,
    extra_headers: Option<Headers>,
    #[serde_as(as = "DefaultOnNull")]
    #[serde(default)]
    extra_query: JsonObject,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

fn decode<T>(data: Object) -> Result<T, CallError>
where
    T: DeserializeOwned,
{
    serde_path_to_error::deserialize(JsonValue::Object(data)).map_err(|error| {
        let name = if let Some(Segment::Map { key }) = error.path().iter().next() {
            key.clone()
        } else {
            "request".to_owned()
        };
        CallError::Field {
            name,
            source: error.into_inner(),
        }
    })
}

fn params<'call>(
    extra_headers: Option<&'call Headers>,
    extra_query: &'call JsonObject,
    seconds: Option<f64>,
    custom_llm_provider: Option<&'call str>,
    kwargs: &'call JsonObject,
) -> Result<EvalsCallParams<'call>, CallError> {
    let timeout = seconds.map(Duration::try_from_secs_f64).transpose()?;
    Ok(EvalsCallParams {
        extra_headers,
        extra_query,
        timeout,
        custom_llm_provider,
        kwargs,
    })
}

impl Listing {
    fn as_call(&self) -> Result<ListEvalsCall<'_>, CallError> {
        Ok(ListEvalsCall {
            limit: self.limit,
            after: self.after.as_deref(),
            before: self.before.as_deref(),
            order: self.order,
            order_by: self.order_by,
            params: params(
                self.extra_headers.as_ref(),
                &self.extra_query,
                self.timeout,
                self.custom_llm_provider.as_deref(),
                &self.kwargs,
            )?,
        })
    }
}

impl Routes {
    pub(super) async fn invoke(
        &self,
        operation: Operation,
        data: Object,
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
        let collection = EvalsCreateListService {
            handler: &BASE_LLM_HTTP_HANDLER,
            configs: &self.configs,
            client: &self.server.shared.client,
            core: &self.core,
            redactor: &self.server.executor.redactor,
        };
        let item = EvalsGetUpdateService {
            handler: collection.handler,
            configs: collection.configs,
            client: collection.client,
            core: collection.core,
            redactor: collection.redactor,
        };
        let services = Services { collection, item };
        services.dispatch(operation, data, logging, &env).await
    }
}

struct Services<'deps> {
    collection: EvalsCreateListService<'deps, BaseLlmHttpHandler, EvalsConfigs>,
    item: EvalsGetUpdateService<'deps, BaseLlmHttpHandler, EvalsConfigs>,
}

impl Services<'_> {
    async fn dispatch(
        &self,
        operation: Operation,
        data: Object,
        logging: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<JsonValue, CallError> {
        match operation {
            Operation::Create => self.create(decode(data)?, logging, env).await,
            Operation::List => {
                let page: Listing = decode(data)?;
                let call = &page.as_call()?;
                let listing = EvalListing { call, logging, env };
                let result = self
                    .collection
                    .alist_evals(listing)
                    .await
                    .map_err(Box::new)?;
                Ok(serde_json::to_value(result)?)
            }
            Operation::Get => {
                let item: Retrieval = decode(data)?;
                let call = &GetEvalCall {
                    eval_id: &item.eval_id,
                    params: params(
                        item.extra_headers.as_ref(),
                        &item.extra_query,
                        item.timeout,
                        item.custom_llm_provider.as_deref(),
                        &item.kwargs,
                    )?,
                };
                let retrieval = EvalRetrieval { call, logging, env };
                let eval = self.item.aget_eval(retrieval).await.map_err(Box::new)?;
                Ok(serde_json::to_value(eval)?)
            }
        }
    }

    async fn create(
        &self,
        fields: Creation,
        logging: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<JsonValue, CallError> {
        let call = &CreateEvalCall {
            data_source_config: fields
                .data_source_config
                .ok_or(CallError::Missing("data_source_config"))?,
            testing_criteria: fields
                .testing_criteria
                .ok_or(CallError::Missing("testing_criteria"))?,
            name: fields.name.as_deref(),
            metadata: fields.metadata.as_ref(),
            extra_body: &fields.extra_body,
            params: params(
                fields.extra_headers.as_ref(),
                &fields.extra_query,
                fields.timeout,
                fields.custom_llm_provider.as_deref(),
                &fields.kwargs,
            )?,
        };
        let creation = EvalCreation { call, logging, env };
        let eval = self
            .collection
            .acreate_eval(creation)
            .await
            .map_err(Box::new)?;
        Ok(serde_json::to_value(eval)?)
    }
}
