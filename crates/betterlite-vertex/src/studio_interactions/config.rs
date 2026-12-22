use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::studio_identity::Settings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_core::api::interactions::utils::selection::{
    InteractionConfigs, InteractionsProvider,
};
use betterlite_http::interactions::base::access::ProviderAccess;
use betterlite_http::interactions::base::{Params, PreparedRequest, RequestHeaders};
use betterlite_http::interactions::create::CompleteUrlRequest;
use betterlite_http::interactions::get::{EnvironmentRequest, InteractionIdRequest};
use betterlite_models::resolution::CatalogTables;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::studio_interactions::credentials::{self, StudioParams};
use crate::studio_interactions::urls::{self, Lifecycle};
use crate::token_cache::probe::AccessToken;
use crate::vertex_interactions::config::{
    InteractionCall, headers_from_access, lifecycle_from_access, target_from_access,
};
use crate::vertex_interactions::error::VertexInteractionsError;
use crate::vertex_interactions::mint::MintAccessToken;
use crate::vertex_interactions::target::VertexInteractionsTarget;

use self::error::GoogleInteractionError;

mod access;
mod convert;
mod create;
pub mod error;
mod get;
mod lifecycle;
mod params;
mod streaming;
mod tests;

use params::InteractionParams;

pub struct GoogleInteractionsShared {
    pub studio: Settings,
    pub vertex: VertexSettings,
    pub mint: Arc<dyn MintAccessToken>,
    pub tables: CatalogTables,
    pub model_alias_map: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct GoogleInteractionsConfig {
    pub provider: InteractionsProvider,
    pub shared: Arc<GoogleInteractionsShared>,
    pub stream: StreamHandles,
}

#[must_use]
pub fn interaction_configs(
    shared: &Arc<GoogleInteractionsShared>,
    stream: &StreamHandles,
) -> InteractionConfigs<GoogleInteractionsConfig> {
    let studio = GoogleInteractionsConfig {
        provider: InteractionsProvider::GoogleAiStudio,
        shared: Arc::clone(shared),
        stream: stream.clone(),
    };
    let vertex = GoogleInteractionsConfig {
        provider: InteractionsProvider::VertexAi,
        shared: Arc::clone(shared),
        stream: stream.clone(),
    };
    InteractionConfigs {
        studio: Arc::new(studio),
        vertex: Arc::new(vertex),
    }
}

impl GoogleInteractionsConfig {
    async fn vertex_access(
        &self,
        litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, GoogleInteractionError> {
        let params = InteractionParams::parse(litellm_params)?;
        let vertex = params.vertex();
        let access = self
            .shared
            .mint
            .mint(
                vertex.safe_get_vertex_ai_credentials(&self.shared.vertex),
                vertex.safe_get_vertex_ai_project(&self.shared.vertex),
            )
            .await
            .map_err(VertexInteractionsError::Mint)?;
        Ok(Some(ProviderAccess {
            token: access.token,
            project: access.project,
        }))
    }

    fn prepared_lifecycle_request(
        &self,
        request: &InteractionIdRequest<'_>,
        action: Lifecycle,
    ) -> Result<PreparedRequest, GoogleInteractionError> {
        let url = match self.provider {
            InteractionsProvider::GoogleAiStudio => {
                let params = StudioParams {
                    api_key: request.api_key.cloned(),
                };
                urls::lifecycle_request(
                    action,
                    request.interaction_id,
                    Some(request.api_base),
                    &params,
                    &self.shared.studio,
                )?
            }
            InteractionsProvider::VertexAi => self.vertex_interaction_url(request, action)?,
        };
        Ok(PreparedRequest {
            url,
            params: Params::new(),
        })
    }

    fn studio_environment(&self, request: &EnvironmentRequest<'_>) -> RequestHeaders {
        let caller = caller_headers(request);
        let params = request.litellm_params.map(|_params| StudioParams {
            api_key: request.api_key.cloned(),
        });
        let headers =
            credentials::validate_environment(&caller, params.as_ref(), &self.shared.studio);
        headers.into_iter().collect()
    }

    fn vertex_target(
        &self,
        request: &CompleteUrlRequest<'_>,
    ) -> Result<VertexInteractionsTarget, GoogleInteractionError> {
        let params = InteractionParams::parse(request.litellm_params)?;
        let call = InteractionCall {
            api_base: Some(request.api_base),
            params: params.vertex(),
            settings: &self.shared.vertex,
        };
        let access = access_token(request.access);
        let target = target_from_access(&call, &access)?;
        Ok(target)
    }

    fn vertex_interaction_url(
        &self,
        request: &InteractionIdRequest<'_>,
        action: Lifecycle,
    ) -> Result<String, GoogleInteractionError> {
        let params = InteractionParams::parse(request.litellm_params)?;
        let call = InteractionCall {
            api_base: Some(request.api_base),
            params: params.vertex(),
            settings: &self.shared.vertex,
        };
        let access = access_token(request.access);
        let prepared = lifecycle_from_access(&call, &access, action, request.interaction_id)?;
        Ok(prepared.url)
    }
}

fn caller_headers(request: &EnvironmentRequest<'_>) -> IndexMap<String, String> {
    request
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

fn vertex_environment(request: &EnvironmentRequest<'_>) -> RequestHeaders {
    let caller = caller_headers(request);
    let access = access_token(request.access);
    let headers = headers_from_access(&access, &caller);
    headers.into_iter().collect()
}

fn access_token(access: Option<&ProviderAccess>) -> AccessToken {
    match access {
        Some(given) => AccessToken {
            token: given.token.clone(),
            project: given.project.clone(),
        },
        None => AccessToken {
            token: SecretString::from(""),
            project: String::new(),
        },
    }
}
