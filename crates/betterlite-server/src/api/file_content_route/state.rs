use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_error::proxy_exception::ProxyException;

use super::handler::content;
use super::key::ContentKey;
use super::ports::{ContentHooks, ContentOpener};
use crate::pre_call_step::PreCall;

// the authenticated caller every content request runs as
pub(crate) struct Caller<'call> {
    pub(crate) principal: &'call Principal,
    pub(crate) auth: &'call UserAPIKeyAuth,
}

// Everything get_file_content reads: the router ports, the pre-call step, the opener, the hooks and the body limits
pub(crate) struct FileContentState<Catalog, Grants> {
    pub(crate) catalog: Option<Arc<Catalog>>,
    pub(crate) grants: Arc<Grants>,
    pub(crate) opener: Arc<dyn ContentOpener>,
    pub(crate) hooks: Arc<dyn ContentHooks>,
    pub(crate) pre_call: Arc<dyn PreCall<ContentKey>>,
    pub(crate) managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub(crate) require_managed_files: bool,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) limits: ApiLimits,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) version: String,
}

impl<Catalog, Grants> FileContentState<Catalog, Grants>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    // the three LiteLLM aliases, mounted once and ahead of the generic file-id routes
    pub(crate) fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route(
                "/{provider}/v1/files/{*rest}",
                get(content::<Catalog, Grants>),
            )
            .route("/v1/files/{*rest}", get(content::<Catalog, Grants>))
            .route("/files/{*rest}", get(content::<Catalog, Grants>))
            .with_state(self)
    }
}
