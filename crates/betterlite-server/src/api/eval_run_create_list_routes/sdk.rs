use std::time::Duration;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::skills_evals::EvalsConfigTag;
use betterlite_core::api::eval_http::error::EvalHttpError;
use betterlite_core::api::eval_http::exchange::{EvalConfig, EvalConnection};
use betterlite_core::api::eval_run_create_list::EvalRunCreateList;
use betterlite_core::api::eval_run_create_list::args::{CreateRunArgs, ListRunsArgs};
use betterlite_core::api::eval_run_create_list::error::EvalRunCallError;
use betterlite_core::api::eval_run_create_list::providers::{
    CreateRunCall, EvalRunProviders, ListRunsCall, PendingCreateRun, PendingListRuns, RunTransport,
};
use betterlite_core::api::eval_run_http::{create_run_handler, list_runs_handler};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Extra;
use betterlite_openai::evals::openai::OpenAiEvalsConfig;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use serde::Deserialize;

use super::reply::Failure;
use crate::api::eval_call_route::EvalCallKind;
use crate::state::ServerState;

pub(super) type Service = EvalRunCreateList<Configs, Transport>;

pub(super) struct Configs(OpenAiEvalsConfig);
pub(super) struct Transport(ProxiedClient);

pub(super) fn service(server: &ServerState) -> Result<Service, RedactionError> {
    let settings = &server.config.sections.resource_sdk_settings;
    let openai = OpenAiEvalsConfig {
        api_key: settings.api_key.clone(),
        openai_key: settings.openai_key.clone(),
        env_api_key: settings.openai_api_key.clone(),
    };
    Ok(EvalRunCreateList {
        providers: Configs(openai),
        transport: Transport(server.shared.client.clone()),
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        request_timeout: server.shared.client.limits.read_timeout,
    })
}

impl EvalRunProviders for Configs {
    fn evals_config(&self, tag: EvalsConfigTag) -> Option<EvalConfig<'_>> {
        match tag {
            EvalsConfigTag::OpenAI => Some(&self.0),
        }
    }
}

impl Transport {
    async fn send<T, Handler>(
        &self,
        config: EvalConfig<'_>,
        url: String,
        headers: Headers,
        handler: Handler,
    ) -> Result<T, EvalRunCallError>
    where
        Handler: AsyncFnOnce(&EvalConnection<'_>) -> Result<T, EvalHttpError>,
    {
        let connection = EvalConnection {
            config,
            client: &self.0,
            url: &url,
            headers: &headers,
        };
        handler(&connection)
            .await
            .map_err(EvalRunCallError::Transport)
    }
}

impl RunTransport for Transport {
    fn create_run<'call>(
        &'call self,
        mut log: LogContext<'call, '_>,
        call: CreateRunCall<'call>,
    ) -> PendingCreateRun<'call> {
        let CreateRunCall {
            config,
            url,
            headers,
            body,
            timeout,
            ..
        } = call;
        Box::pin(self.send(config, url, headers, async move |connection| {
            create_run_handler(connection, &mut log, Some(timeout), &body).await
        }))
    }

    fn list_runs<'call>(
        &'call self,
        mut log: LogContext<'call, '_>,
        call: ListRunsCall<'call>,
    ) -> PendingListRuns<'call> {
        Box::pin(self.send(
            call.config,
            call.url,
            call.headers,
            async move |connection| list_runs_handler(connection, &mut log, &call.query).await,
        ))
    }
}

#[derive(Deserialize)]
struct Creation {
    eval_id: String,
    data_source: Option<Object>,
    name: Option<String>,
    metadata: Option<Object>,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_body: Option<Object>,
    extra_query: Option<Object>,
    timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: Extra,
}

#[derive(Deserialize)]
struct Listing {
    eval_id: String,
    limit: Option<i64>,
    after: Option<String>,
    before: Option<String>,
    order: Option<String>,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Object>,
    timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: Extra,
}

async fn dispatch(
    service: &Service,
    kind: EvalCallKind,
    fields: Object,
    log: LogContext<'_, '_>,
) -> Result<Response, Failure> {
    let data = JsonValue::Object(fields);
    if kind == EvalCallKind::CreateRun {
        let run: Creation = serde_path_to_error::deserialize(data)?;
        let request = CreateRunArgs {
            eval_id: &run.eval_id,
            data_source: run.data_source.as_ref().ok_or(Failure::MissingSource)?,
            name: run.name.as_deref(),
            metadata: run.metadata.as_ref(),
            extra_headers: run.extra_headers.as_ref(),
            extra_query: run.extra_query.as_ref(),
            extra_body: run.extra_body.as_ref(),
            timeout: run.timeout.map(Duration::try_from_secs_f64).transpose()?,
            custom_llm_provider: run.custom_llm_provider.as_deref(),
            kwargs: &run.kwargs,
        };
        Ok(Json(service.acreate_run(request, log).await?).into_response())
    } else {
        let list: Listing = serde_path_to_error::deserialize(data)?;
        let request = ListRunsArgs {
            eval_id: &list.eval_id,
            limit: list.limit,
            after: list.after.as_deref(),
            before: list.before.as_deref(),
            order: list.order.as_deref(),
            extra_headers: list.extra_headers.as_ref(),
            extra_query: list.extra_query.as_ref(),
            timeout: list.timeout.map(Duration::try_from_secs_f64).transpose()?,
            custom_llm_provider: list.custom_llm_provider.as_deref(),
            kwargs: &list.kwargs,
        };
        Ok(Json(service.alist_runs(request, log).await?).into_response())
    }
}

pub(super) async fn execute(
    service: &Service,
    kind: EvalCallKind,
    fields: Object,
    logging: &mut LoggingState,
    server: &ServerState,
) -> Result<Response, Failure> {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &service.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: server.virtual_key_auth.clock.now().fixed_offset(),
    };
    let log = LogContext {
        state: logging,
        env: &env,
    };
    dispatch(service, kind, fields, log).await
}
