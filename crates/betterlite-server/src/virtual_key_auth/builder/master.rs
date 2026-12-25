use super::{Builder, Resolved};
use crate::auth::auth_identity::StageFailure;
use crate::auth::{auth_cached_sessions, auth_key_lookup, master_database_auth};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::user_roles::UserRole;
use secrecy::{ExposeSecret as _, SecretString};

pub(super) async fn credential_gate(
    builder: &mut Builder<'_>,
    selected: Option<SecretString>,
) -> Result<Resolved, StageFailure> {
    match builder.master {
        Some(master) => master_gate(builder, selected, master).await,
        None => internal_user_identity(builder, selected.as_ref()),
    }
}

fn internal_user_identity(
    builder: &Builder<'_>,
    selected: Option<&SecretString>,
) -> Result<Resolved, StageFailure> {
    let token = constructed_identity(
        selected,
        Some(UserRole::InternalUser),
        builder.received.span.clone(),
    )
    .map_err(|error| builder.failure(error))?;
    // dev mode trusts the presented key without authenticating it, so the request carries no caller
    Ok(Resolved {
        token,
        context: None,
        project_principal: false,
    })
}

async fn master_gate(
    builder: &mut Builder<'_>,
    selected: Option<SecretString>,
    master: &SecretString,
) -> Result<Resolved, StageFailure> {
    let Some(presented) = selected.clone() else {
        return Err(builder.failure("No api key passed in.".to_owned()));
    };
    if presented.expose_secret().is_empty() {
        let message = "Malformed API Key passed in. Ensure Key has `Bearer ` prefix.".to_owned();
        return Err(builder.failure(message));
    }
    if builder.route == "/user/auth" {
        return user_auth(builder);
    }
    let is_master = auth_cached_sessions::session(Some(&presented), Some(master));
    if !is_master && let Some(resolved) = authenticator_credential(builder, &presented).await? {
        return Ok(resolved);
    }
    let request = MasterDatabaseRequest {
        presented: PresentedCredential::Text(presented.clone()),
        is_master_key_valid: is_master,
        resolved_token: None,
        request_data: builder.body.clone(),
        route: builder.route.to_owned(),
        start_time: builder
            .received
            .at
            .unwrap_or_else(|| builder.state.virtual_key_auth.clock.now())
            .fixed_offset(),
        parent_otel_span: builder.received.span.clone(),
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    };
    let resolver = master_database_auth::resolver_for(builder.state).await;
    let outcome = master_database_auth::resolve(builder.state, resolver, request, master).await?;
    *builder.body = outcome.request_data;
    Ok(Resolved {
        token: outcome.token,
        context: None,
        project_principal: true,
    })
}

// The older key lookup answers when no master_and_database resolver is installed.
async fn authenticator_credential(
    builder: &Builder<'_>,
    presented: &SecretString,
) -> Result<Option<Resolved>, StageFailure> {
    if master_database_auth::resolver_for(builder.state)
        .await
        .is_some()
    {
        return Ok(None);
    }
    let Some(authenticator) = auth_key_lookup::authenticator_for(&builder.parts.extensions) else {
        return Ok(None);
    };
    let outcome = authenticator
        .authenticate(presented.expose_secret())
        .await
        .map_err(|error| {
            StageFailure::KeyLookup(Box::new(
                as_proxy_exception(&error.failure()).exception().clone(),
            ))
        })?;
    Ok(Some(Resolved {
        token: outcome.auth,
        context: None,
        project_principal: true,
    }))
}

fn user_auth(builder: &Builder<'_>) -> Result<Resolved, StageFailure> {
    if builder
        .state
        .config
        .sections
        .virtual_key_auth
        .allow_user_auth
    {
        let token =
            constructed_identity(None, None, None).map_err(|error| builder.failure(error))?;
        return Ok(Resolved {
            token,
            context: None,
            project_principal: true,
        });
    }
    Err(builder.failed(AuthFailure::Http {
        detail: "'allow_user_auth' not set or set to False".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    }))
}
