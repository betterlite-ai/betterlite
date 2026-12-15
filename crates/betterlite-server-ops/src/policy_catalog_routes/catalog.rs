use super::RouteError;
use betterlite_env::flag;
use betterlite_http::proxy::{
    ProxiedClient,
    outbound::{OutboundRequest, RequestBody},
    transport_error::TransportError,
};
use betterlite_policy::template_catalog::{TemplateCatalogError, TemplateRecord, local_templates};
use http::{HeaderMap, Method, StatusCode};
use serde_json::value::{RawValue, to_raw_value};
use std::time::Duration;
use thiserror::Error;
use url::{ParseError, Url};

pub const POLICY_TEMPLATES_GITHUB_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/policy_templates.json";
pub const CATALOG_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub struct PolicyCatalogSettings {
    pub local_only: bool,
}

impl PolicyCatalogSettings {
    pub fn from_env<Get>(get: Get) -> Self
    where
        Get: FnOnce(&str) -> Option<String>,
    {
        let name = "LITELLM_LOCAL_POLICY_TEMPLATES";
        let value = get(name).unwrap_or_default();
        // This endpoint accepts fewer spellings than the shared flag parser.
        let normalized = value.trim().to_ascii_lowercase();
        Self {
            local_only: normalized != "on" && flag(name, &normalized) == Ok(Some(true)),
        }
    }
}

type LocalSource = fn() -> Result<Vec<TemplateRecord>, TemplateCatalogError>;

#[derive(Clone)]
pub struct PolicyCatalogFetcher {
    client: ProxiedClient,
    pub(super) url: Url,
    pub(super) deadline: Duration,
    pub(super) local: LocalSource,
}

#[derive(Debug, Error)]
enum FetchError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    InvalidBody(#[from] serde_json::Error),
}

impl PolicyCatalogFetcher {
    pub fn new(client: ProxiedClient, url: &str, deadline: Duration) -> Result<Self, ParseError> {
        let endpoint = Url::parse(url)?;
        Ok(Self {
            client,
            url: endpoint,
            deadline,
            local: local_templates,
        })
    }
    async fn remote(&self) -> Result<Option<Box<RawValue>>, FetchError> {
        let response = self
            .client
            .send(OutboundRequest {
                method: Method::GET,
                url: self.url.clone(),
                query: Vec::new(),
                headers: HeaderMap::new(),
                body: RequestBody::Empty,
                deadline: self.deadline,
            })
            .await?;
        if response.response.status() != StatusCode::OK {
            return Ok(None);
        }
        let bytes = response.buffered(self.client.limits.body_bytes).await?;
        let body: Box<RawValue> = serde_json::from_slice(&bytes.body)?;
        Ok(body.get().starts_with('[').then_some(body))
    }
    pub(super) async fn templates(
        &self,
        settings: PolicyCatalogSettings,
    ) -> Result<Box<RawValue>, RouteError> {
        if !settings.local_only {
            match self.remote().await {
                Ok(Some(records)) => return Ok(records),
                Ok(None) => {}
                Err(error) => tracing::debug!(
                    "Failed to fetch policy templates from GitHub, using local backup: {error}"
                ),
            }
        }
        Ok(to_raw_value(&(self.local)()?)?)
    }
}
