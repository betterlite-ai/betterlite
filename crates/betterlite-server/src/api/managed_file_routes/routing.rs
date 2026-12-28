use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::file_credentials::hints::ModelHints;
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::managed_file_routes::{Target, target};
use betterlite_core::api::model_credentials::{
    CredentialLookupError, apply_team_trusted, trusted_snapshot,
};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_credentials::resolve::credentials_with_provider;
use secrecy::SecretString;

use super::{Call, Failure, Fields, envelope, last_query_value, refused};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants};
use crate::api::proxy_endpoint_support::CREDENTIAL_FIELDS;
use crate::api::vector_file_resolution::header_text;
use crate::state::entity_model_access::content::production_rule;

pub(super) async fn resolve(
    call: &Call<'_>,
    data: &mut Fields,
    provider: &str,
) -> Result<(Target, RoutingOutcome), Failure> {
    let server = &call.state.server;
    let installed = server
        .shared
        .router
        .get()
        .map(|router| ConfigCatalog { router });
    let catalog = installed.as_ref();
    let outcome = route(call, catalog, data).await?;
    let mut selected = target(data, &call.path.rest, provider, &outcome).map_err(envelope)?;
    if let (Some(model), Some(source), Some(fields)) =
        (&outcome.model, catalog, &outcome.credentials)
    {
        selected.trusted = Some(snapshot(source, model, fields)?);
    } else {
        let context = ExpansionContext {
            providers: &NoProviders,
            credentials: &CredentialSnapshot::default(),
            deployments: None,
        };
        selected.trusted =
            apply_team_trusted(data, catalog, call.caller.principal, provider, &context)
                .map_err(|error| refused(500, &error))?;
    }
    for key in [
        "s3_access_key_id",
        "s3_secret_access_key",
        "aws_session_token",
        "aws_web_identity_token",
        "azure_ad_token",
        "azure_password",
    ] {
        data.shift_remove(key);
    }
    Ok((selected, outcome))
}

// B1033 keeps keys out of hook data. Restore them only if this is still the authorized deployment.
fn snapshot(
    catalog: &ConfigCatalog,
    model: &str,
    fields: &Fields,
) -> Result<TrustedCredentials, Failure> {
    let entry = credentials_with_provider(
        &catalog.router.catalog_snapshot(),
        model,
        None,
        &CredentialSnapshot::default(),
    )
    .map_err(|error| refused(500, &error))?
    .ok_or_else(|| refused(500, &"Model credentials are no longer available"))?;
    let mut visible = entry.fields;
    let mut trusted = trusted_snapshot(&visible);
    if let Some(value @ Json::Object(_)) = visible.get("vertex_credentials") {
        let text = serde_json::to_string(value).map_err(|error| refused(500, &error))?;
        trusted
            .values
            .insert("vertex_credentials".to_owned(), SecretString::from(text));
    }
    if let Some(Json::Bool(flag)) = visible.get("allow_legacy_cloud_file_ids") {
        trusted.values.insert(
            "allow_legacy_cloud_file_ids".to_owned(),
            SecretString::from(flag.to_string()),
        );
    }
    for key in CREDENTIAL_FIELDS {
        visible.shift_remove(key);
    }
    if &visible != fields {
        return Err(refused(
            500,
            &"Model credentials changed during file deletion",
        ));
    }
    Ok(trusted)
}

async fn route(
    call: &Call<'_>,
    catalog: Option<&ConfigCatalog>,
    data: &Fields,
) -> Result<RoutingOutcome, Failure> {
    let server = &call.state.server;
    let hints = ModelHints {
        body: text_of(data, "model"),
        query: last_query_value(call.parts.uri.query(), "model"),
        header: header_text(&call.parts.headers, "x-litellm-model"),
    };
    let request = RoutingRequest {
        file_id: &call.path.rest,
        hints: &hints,
        check_file_id_encoding: true,
    };
    let rule = production_rule(
        server,
        call.caller.auth,
        &server.shared.http.tracker,
        catalog,
    )?;
    let grants = ContentGrants::Entity {
        rule: &rule,
        max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    handle_model_based_routing(catalog, &grants, &request, call.caller.principal)
        .await
        .map_err(denied)
}

fn denied(error: AuthorizedCredentialsError<ProxyException, ProxyException>) -> Failure {
    match error {
        AuthorizedCredentialsError::Unauthorized(exception)
        | AuthorizedCredentialsError::Credentials(CredentialLookupError::Source {
            source: exception,
            ..
        }) => Box::new(exception),
        AuthorizedCredentialsError::Credentials(source) => {
            refused(source.status().unwrap_or(500), &source)
        }
    }
}
