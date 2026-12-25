use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use indexmap::IndexMap;

use super::super::RequestParking;
use super::super::arming::StreamProducer;
use super::support::{FakeBases, Hooked, Listed, caller_key, hook_execution, installed_parts};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::parking::{StreamParking, stream_parking};
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::passthrough_runtime::tests::base;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;
use crate::stream_cleanup::ports::RequestLogging as _;

pub(crate) const GUARD: &str = "post-call-guard";

// a server whose success callbacks record what they got, with the pass-through runtime B8640 installs at startup
pub(crate) fn recorded_runtime(
    state: &Arc<ServerState>,
) -> (Arc<SeenSuccesses>, Arc<PassThroughRuntime>) {
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(state, &seen);
    let runtime = Arc::new(PassThroughRuntime::new(base()));
    let set = state.shared.pass_through_logging.set(Arc::clone(&runtime));
    assert!(matches!(set, Ok(())), "the runtime is installed once");
    (seen, runtime)
}

// a post_call guardrail ProxyLogging lists, with stream parts whose bases answer it, so a stream arms its log
pub(crate) fn guard_post_call(state: &ServerState) {
    let logging = &state.shared.proxy_logging;
    let post_call = Some(LitellmParamsMode::One("post_call".to_owned()));
    let bases = FakeBases(BTreeMap::from([(GUARD, post_call)]));
    install_stream_parts(logging, installed_parts(&hook_execution(bases))).unwrap();
    let hooked = Arc::new(Hooked::named(GUARD, Ok(None)));
    let listed: Arc<dyn ProxyCallback> = hooked;
    add_guardrail_callbacks(logging, Arc::new(Listed(vec![listed])));
}

// the Counter server.rs layers on every route
pub(crate) fn state_counter(state: &ServerState) -> Arc<Counter> {
    let client = Arc::new(state.shared.client.clone());
    let catalog = Arc::clone(&state.shared.model_cost.load().catalog);
    Arc::new(runtime_counter(&state.config, &client, &catalog).unwrap())
}

// what the end-of-stream guardrail leaves on the request's state before the stream hooks fire the parked log
pub(crate) fn record_guardrail_run(request: &Mutex<LoggingState>) {
    let entry: Json = serde_json::from_str(
        r#"[{"guardrail_name":"post-call-guard","guardrail_status":"success"}]"#,
    )
    .unwrap();
    let mut state = request.lock().unwrap();
    let metadata = state
        .litellm_params
        .entry("metadata".to_owned())
        .or_insert_with(|| Json::Object(IndexMap::new()));
    let Json::Object(fields) = metadata else {
        panic!("the request's metadata is no object");
    };
    fields.insert("standard_logging_guardrail_information".to_owned(), entry);
}

// _fire_deferred_stream_logging through the generator's cleanup port, as the stream hooks reach it after the end-of-stream guardrails
pub(crate) fn fire_deferred(
    state: &ServerState,
    request: &Arc<Mutex<LoggingState>>,
    parking: &Arc<RequestParking>,
) {
    let logging = ChatRequestLogging {
        logged: Some(LoggedRequest {
            state: Arc::clone(request),
            parking: Some(Arc::clone(parking)),
            success: SuccessExit::for_server(state).unwrap().handler,
        }),
        tracker: state.shared.http.tracker.clone(),
        now: SystemTime::now,
    };
    logging.fire_deferred_logging(&JsonObject::new());
}

// the fired task has handed the parked Job to the runtime's worker, the worker ran it and the callbacks it started have ended
pub(crate) async fn fired_and_run(state: &ServerState, runtime: &PassThroughRuntime) {
    drain_tasks(state).await;
    let _ran = runtime.worker.flush().await;
    drain_tasks(state).await;
}

// the arming a native route runs before its stream takes a chunk, over the runtime's stream worker
pub(crate) async fn arm_native(
    state: &Arc<ServerState>,
    runtime: &PassThroughRuntime,
    request: &Arc<Mutex<LoggingState>>,
    route_type: RouteType,
) -> Option<Arc<RequestParking>> {
    let data: JsonObject = serde_json::from_str(r#"{"stream":true}"#).unwrap();
    let counted = state_counter(state);
    let worker = Arc::clone(&runtime.worker);
    let key = caller_key();
    let arm = StreamParking {
        server: state,
        state: request,
        data: &data,
        counter: &counted,
        key: &key,
        exit: SuccessExit::for_server(state).unwrap(),
        route_type,
    };
    let armed = stream_parking(arm, StreamProducer::Native(worker)).await;
    armed.unwrap()
}

pub(crate) fn job_parked(parking: &RequestParking) -> bool {
    parking.parked_job.lock().unwrap().is_some()
}
