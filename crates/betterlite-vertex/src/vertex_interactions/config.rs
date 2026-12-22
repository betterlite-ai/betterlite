use std::sync::Arc;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::vertex_location::validate_vertex_location;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::credential_sources::getters::VertexParams;
use crate::endpoint_target::target::get_api_base;
use crate::model_urls::error::VertexUrlError;
use crate::studio_interactions::credentials::RequestHeaders;
use crate::studio_interactions::urls::Lifecycle;
use crate::token_cache::probe::AccessToken;

use super::DEFAULT_LOCATION;
use super::error::VertexInteractionsError;
use super::mint::MintAccessToken;
use super::request::{EmptyBody, LifecycleRequest};
use super::target::VertexInteractionsTarget;

#[derive(Debug, Clone, Copy)]
pub struct InteractionCall<'call> {
    pub api_base: Option<&'call str>,
    pub params: VertexParams<'call>,
    pub settings: &'call VertexSettings,
}

pub struct VertexInteractionsConfig {
    pub mint: Arc<dyn MintAccessToken>,
}

// interactions default to global, independent of the ordinary Vertex region fallback
pub(crate) fn target_from_access(
    call: &InteractionCall<'_>,
    access: &AccessToken,
) -> Result<VertexInteractionsTarget, VertexInteractionsError> {
    if access.project.is_empty() {
        return Err(VertexInteractionsError::MissingProject);
    }
    let location = validate_vertex_location(Some(
        call.params
            .explicit_vertex_ai_location()
            .unwrap_or(DEFAULT_LOCATION),
    ))
    .map_err(|error| VertexInteractionsError::Location(VertexUrlError::from(error)))?;
    let base_url =
        get_api_base(call.api_base, Some(location)).map_err(VertexInteractionsError::ApiBase)?;
    Ok(VertexInteractionsTarget {
        base_url,
        project_id: access.project.clone(),
        location: location.to_owned(),
    })
}

pub(crate) fn headers_from_access(
    access: &AccessToken,
    caller: &IndexMap<String, String>,
) -> RequestHeaders {
    let mut headers: RequestHeaders = IndexMap::with_capacity(caller.len().saturating_add(2));
    headers.insert(
        "Content-Type".to_owned(),
        SecretString::from("application/json"),
    );
    headers.insert(
        "Authorization".to_owned(),
        SecretString::from(format!("Bearer {}", access.token.expose_secret())),
    );
    for (name, value) in caller {
        headers.insert(name.clone(), SecretString::from(value.as_str()));
    }
    headers
}

// :cancel stays outside the encoded id, so the encoder never escapes the colon
pub(crate) fn lifecycle_from_access(
    call: &InteractionCall<'_>,
    access: &AccessToken,
    action: Lifecycle,
    interaction_id: &str,
) -> Result<LifecycleRequest, VertexInteractionsError> {
    let interaction_url = target_from_access(call, access)?.interaction_url(interaction_id)?;
    let suffix = match action {
        Lifecycle::Get | Lifecycle::Delete => "",
        Lifecycle::Cancel => ":cancel",
    };
    Ok(LifecycleRequest {
        url: format!("{interaction_url}{suffix}"),
        body: EmptyBody::default(),
    })
}

impl VertexInteractionsConfig {
    async fn mint_for_interaction_call(
        &self,
        call: &InteractionCall<'_>,
    ) -> Result<AccessToken, VertexInteractionsError> {
        self.mint
            .mint(
                call.params.safe_get_vertex_ai_credentials(call.settings),
                call.params.safe_get_vertex_ai_project(call.settings),
            )
            .await
            .map_err(VertexInteractionsError::Mint)
    }

    pub async fn target(
        &self,
        call: &InteractionCall<'_>,
    ) -> Result<VertexInteractionsTarget, VertexInteractionsError> {
        match self.mint_for_interaction_call(call).await {
            Ok(access) => target_from_access(call, &access),
            Err(error) => Err(VertexInteractionsError::Mint(error)),
        }
    }

    pub async fn get_complete_url(
        &self,
        call: &InteractionCall<'_>,
        stream: bool,
    ) -> Result<String, VertexInteractionsError> {
        let url = self.target(call).await?.collection_url();
        Ok(if stream {
            format!("{url}?alt=sse")
        } else {
            url
        })
    }

    // the Vertex override mints again here and only adds JSON and Bearer, so caller headers win over both
    pub async fn headers(
        &self,
        call: &InteractionCall<'_>,
        caller: &IndexMap<String, String>,
    ) -> Result<RequestHeaders, VertexInteractionsError> {
        Ok(headers_from_access(
            &self.mint_for_interaction_call(call).await?,
            caller,
        ))
    }

    pub async fn lifecycle_request(
        &self,
        call: &InteractionCall<'_>,
        action: Lifecycle,
        interaction_id: &str,
    ) -> Result<LifecycleRequest, VertexInteractionsError> {
        lifecycle_from_access(
            call,
            &self.mint_for_interaction_call(call).await?,
            action,
            interaction_id,
        )
    }
}
