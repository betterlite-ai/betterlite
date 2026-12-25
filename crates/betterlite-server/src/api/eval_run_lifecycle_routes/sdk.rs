use std::time::Duration;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_run_lifecycle::error::RunAction;
use betterlite_core::api::eval_run_lifecycle::handlers::HttpRunHandlers;
use betterlite_core::api::eval_run_lifecycle::{
    EvalRunDeps, EvalRunRequest, acancel_run, adelete_run, aget_run,
};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_models::decisions::Extra;
use betterlite_openai::evals::types::Run;
use betterlite_openai::openai_base_config::{Headers, Object};
use serde::Deserialize;
use tokio::sync::OnceCell;

use super::{Failure, RunFailure, RunLifecycleState};
use crate::api::anthropic_messages_routes::restamp;
use crate::pre_call::step_port::PreCallOutput;
use crate::state::ServerState;

mod handlers;

#[derive(Deserialize)]
struct Arguments {
    eval_id: String,
    run_id: String,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Object>,
    timeout: Option<f64>,
    #[serde(flatten)]
    kwargs: Extra,
}

impl Arguments {
    fn request(&self) -> Result<EvalRunRequest<'_>, Failure> {
        let timeout = self.timeout.map(Duration::try_from_secs_f64).transpose()?;
        Ok(EvalRunRequest {
            eval_id: &self.eval_id,
            run_id: &self.run_id,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            extra_headers: self.extra_headers.as_ref(),
            extra_query: self.extra_query.as_ref(),
            timeout,
            kwargs: &self.kwargs,
        })
    }
}

fn environment(server: &ServerState) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: server.virtual_key_auth.clock.now().fixed_offset(),
    }
}

pub(super) async fn invoke(
    state: &RunLifecycleState,
    action: RunAction,
    fields: Object,
    prepared: &mut PreCallOutput,
    client_model: Option<&str>,
) -> Result<Response, RunFailure> {
    let args: Arguments =
        serde_path_to_error::deserialize(JsonValue::Object(fields)).map_err(Failure::from)?;
    let request = args.request()?;
    let client = &state.server.shared.client;
    let env = environment(&state.server);
    let handler = handlers::ProxyHandlers {
        http: HttpRunHandlers { client, env: &env },
        invalid_reply: OnceCell::new(),
    };
    let global = state.server.config.sections.routing_timeouts.global;
    let deps = EvalRunDeps {
        handler: &handler,
        config: &state.config,
        redactor: env.redactor,
        request_timeout: Duration::try_from_secs_f64(global.seconds).map_err(Failure::from)?,
    };
    let logging = &mut prepared.logging;
    Ok(match action {
        RunAction::Get => {
            let run = aget_run(&deps, &request, logging)
                .await
                .map_err(|error| handler.get_failure(error))?;
            run_response(run, &prepared.data, client_model)
        }
        RunAction::Cancel => Json(
            acancel_run(&deps, &request, logging)
                .await
                .map_err(Box::new)?,
        )
        .into_response(),
        RunAction::Delete => Json(
            adelete_run(&deps, &request, logging)
                .await
                .map_err(Box::new)?,
        )
        .into_response(),
    })
}

fn run_response(mut run: Run, data: &Object, client_model: Option<&str>) -> Response {
    // Run declares model even when the upstream omitted it.
    let mut stamp = Object::from_iter([("model".to_owned(), JsonValue::Null)]);
    restamp::override_model(&mut stamp, &Object::new(), data, client_model);
    if let Some(JsonValue::String(model)) = stamp.remove("model") {
        run.model = Some(model);
    }
    Json(run).into_response()
}
