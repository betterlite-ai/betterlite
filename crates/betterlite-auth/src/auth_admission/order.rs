use crate::agent_policy::invocation::invocation_target;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_errors::handler::FailedRequest;
use crate::auth_errors::ports::AuthErrorPorts;
use crate::central_auth_checks::input::{EndUserIdResolution, token_key_end_user_budget_id};
use crate::pass_through_registry::PassThroughRegistry;
use crate::virtual_key_routes::caller::RouteCaller;
use crate::virtual_key_routes::route_checks::{CalledRoute, check_virtual_key_route};

use super::error::{AdmissionFailure, from_central};
use super::input::{AdmissionDeps, AdmissionOutcome, AuthorizeInput, CommonChecksRun};
use super::managed::{
    AuthorizedBody, admit_actor, authorized_body, billable, managed_route_gate, prepare_invocation,
};

// _authorize_authenticated_request: the route check and both model rewrites sit outside the protected
// block, and everything in it is answered by B757 except the end-user fallback that follows it.
pub async fn authorize_authenticated_request<Ports>(
    input: AuthorizeInput<'_>,
    deps: &AdmissionDeps<'_, Ports>,
) -> Result<AdmissionOutcome, AdmissionFailure>
where
    Ports: AuthErrorPorts + ?Sized,
{
    let mut input = input;
    check_route(&input, deps.registry)?;
    deps.names
        .normalize(&mut *input.request_data)
        .await
        .map_err(|error| AdmissionFailure::Model(Box::new(error)))?;
    deps.names
        .resolve_alias(&mut *input.request_data)
        .await
        .map_err(|error| AdmissionFailure::Model(Box::new(error)))?;
    if let Err(failure) = guarded(&mut input, deps).await {
        return recover(failure, &input, deps).await;
    }
    fallback_end_user(&mut input, deps.end_users).await?;
    Ok(AdmissionOutcome::Proceed)
}

fn check_route(
    input: &AuthorizeInput<'_>,
    registry: &PassThroughRegistry,
) -> Result<(), AdmissionFailure> {
    let requested = CalledRoute {
        route: input.route,
        method: input.method,
    };
    check_virtual_key_route(requested, &RouteCaller::of_key(&*input.token), registry)
        .map_err(AdmissionFailure::Route)
}

// The try block, in pinned order: admit the managed actor, gate a managed identity's route, build the
// authorized body, prepare the invocation, then run the centralized checks exactly once.
async fn guarded<Ports>(
    input: &mut AuthorizeInput<'_>,
    deps: &AdmissionDeps<'_, Ports>,
) -> Result<(), AuthFailure>
where
    Ports: AuthErrorPorts + ?Sized,
{
    admit_actor(&mut *input.token, deps.managed).await?;
    managed_route_gate(input.route, input.method, &*input.token)?;
    let managed = input.token.extra.managed_agent_policy.is_some();
    let authorized = authorized_body(
        &AuthorizedBody {
            route: input.route,
            body: &*input.request_data,
            cli_model: input.cli_model,
            path_model: input.path_model,
            path_model_name: input.path_model_name,
            query: input.query,
            resolve_model: deps.resolve_model,
        },
        managed,
    )?;
    let target_body = authorized.as_ref().unwrap_or(&*input.request_data);
    if let Some(target_name) = invocation_target(input.route, target_body) {
        prepare_invocation(
            &mut *input.token,
            &target_name,
            billable(&*input.request_data),
            deps.managed,
        )
        .await?;
    }
    if let Some(mut body) = authorized {
        let request = CommonChecksRun {
            token: &mut *input.token,
            route: input.route,
            method: input.method,
            headers: input.headers,
            query: input.query,
            body: &mut body,
            force_virtual_key_checks: input.force_virtual_key_checks,
        };
        return deps.checks.run(request).await.map_err(from_central);
    }
    let request = CommonChecksRun {
        token: &mut *input.token,
        route: input.route,
        method: input.method,
        headers: input.headers,
        query: input.query,
        body: &mut *input.request_data,
        force_virtual_key_checks: input.force_virtual_key_checks,
    };
    deps.checks.run(request).await.map_err(from_central)
}

async fn recover<Ports>(
    failure: AuthFailure,
    input: &AuthorizeInput<'_>,
    deps: &AdmissionDeps<'_, Ports>,
) -> Result<AdmissionOutcome, AdmissionFailure>
where
    Ports: AuthErrorPorts + ?Sized,
{
    let failed = FailedRequest {
        request_data: &*input.request_data,
        route: input.route,
        parent_span: input.token.extra.parent_otel_span.clone(),
        api_key: input.api_key,
        resolved_identity: Some(&*input.token),
        provenance: input.provenance,
        scope_headers: input.scope_headers,
    };
    match deps.handler.handle(failure, failed).await {
        Ok(recovered) => Ok(AdmissionOutcome::Recovered(recovered)),
        Err(error) => Err(AdmissionFailure::Handled(error)),
    }
}

// Defense in depth after the protected block: an existing id (even the empty one) skips extraction,
// and only a resolved, non-null id is assigned. These failures never reach B757.
async fn fallback_end_user(
    input: &mut AuthorizeInput<'_>,
    end_users: &dyn EndUserIdResolution,
) -> Result<(), AdmissionFailure> {
    if input.token.view.end_user_id.is_some() {
        return Ok(());
    }
    let Some(raw) = end_users.raw_id(&*input.request_data, input.headers) else {
        return Ok(());
    };
    let key_budget_id = token_key_end_user_budget_id(&*input.token);
    let resolved = end_users
        .resolve(Some(raw.as_str()), key_budget_id.as_deref())
        .await
        .map_err(|error| AdmissionFailure::EndUser(Box::new(error)))?;
    if resolved.is_some() {
        input.token.view.end_user_id = resolved;
    }
    Ok(())
}
