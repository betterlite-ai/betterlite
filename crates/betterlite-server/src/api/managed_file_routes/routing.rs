use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::file_credentials::hints::ModelHints;
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::managed_file_routes::{Target, target};
use betterlite_core::api::model_credentials::{
    CredentialLookupError, CredentialSource as _, apply_team_trusted,
};
use betterlite_error::proxy_exception::ProxyException;

use super::{Call, Failure, Fields, envelope, last_query_value, refused};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants};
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
    if let Some(model) = &outcome.model {
        if let Some(secret) = catalog.and_then(|source| source.provider_secret(model, None)) {
            selected
                .trusted
                .get_or_insert_default()
                .values
                .insert("api_key".to_owned(), secret);
        }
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
    Ok((selected, outcome))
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
