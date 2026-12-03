use betterlite_auth::auxiliary_routes::MCP_ROUTES;
use betterlite_auth::route_match::classifier::is_llm_api_route;
use betterlite_auth::route_match::templates::{RouteValue, check_route_access};

use crate::api::request_headers::backend_call::backend_call_arguments;
use crate::api::request_headers::header_metadata::add_header_metadata;
use crate::api::request_headers::trace_context::add_otel_trace_id;
// ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
use crate::api::request_metadata_safety::session::apply_missing_session_id_policy;
use crate::api::request_setup_options::session::missing_session_stage;

use super::super::controls::{strip_root_controls, strip_user_api_key_prefix};
use super::super::error::RequestIntakeError;
use super::super::metadata_flow::{
    apply_api_version, apply_backend_arguments, headers_object, initialize_slot, pop_and_normalize,
    write_slot,
};
use super::super::stages::{effective_query, forward_provider_key, proxy_server_request};
use super::IntakeRun;
use super::span_context;

pub(super) fn run(run: &mut IntakeRun<'_>) -> Result<(), RequestIntakeError> {
    strip_root_controls(&mut run.data, run.flags.mock.0);
    pop_and_normalize(&mut run.data, run.settings.limits)?;
    strip_user_api_key_prefix(&mut run.data);
    if run.settings.forward_provider_auth.0 {
        forward_provider_key(&mut run.data, &run.headers.forwarded);
    }
    snapshot_and_prepare_backend(run)?;
    apply_session_policy(run)?;
    write_safe_headers(run);
    Ok(())
}

fn snapshot_and_prepare_backend(run: &mut IntakeRun<'_>) -> Result<(), RequestIntakeError> {
    let arrival_time = run
        .request
        .received_at
        .unwrap_or_else(|| run.clock.now_seconds());
    let snapshot = proxy_server_request(&run.request, &run.headers.safe, &run.data, arrival_time);
    run.data.insert("proxy_server_request".to_owned(), snapshot);
    apply_api_version(&mut run.data, effective_query(&run.request));
    initialize_slot(&mut run.data, run.slot);
    let backend = backend_call_arguments(
        &run.headers.forwarded,
        &run.data,
        &run.principal.facts,
        run.request_headers,
    )?;
    apply_backend_arguments(&mut run.data, &backend);
    run.backend = backend;
    add_header_metadata(
        &run.headers.forwarded,
        &mut run.data,
        run.slot,
        run.settings.limits,
    );
    let parent_span = span_context(&run.principal, &run.request);
    add_otel_trace_id(&mut run.data, run.slot, parent_span);
    Ok(())
}

fn apply_session_policy(run: &mut IntakeRun<'_>) -> Result<(), RequestIntakeError> {
    let inference = is_llm_api_route(&RouteValue::Text(run.request.route.as_str()))
        && !check_route_access(&run.request.route, MCP_ROUTES);
    let policy = run.setup.settings.missing_session_id.as_ref();
    // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
    apply_missing_session_id_policy(&mut run.data, run.slot, policy, inference);
    if let Some(diagnostic) = missing_session_stage(
        &mut run.data,
        run.slot,
        policy,
        inference,
        &run.setup.session_ids,
    )? {
        run.diagnostics.push(diagnostic);
    }
    Ok(())
}

fn write_safe_headers(run: &mut IntakeRun<'_>) {
    write_slot(
        &mut run.data,
        run.slot,
        "headers",
        headers_object(&run.headers.safe),
    );
}
