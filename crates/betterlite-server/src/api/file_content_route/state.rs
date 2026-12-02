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

use super::catalog::{ConfigCatalog, ConfigGrants};
use super::handler::{files_content, provider_content, v1_content};
use super::key::ContentKey;
use super::open::ProductionOpener;
use super::ports::{ContentHooks, ContentOpener, SilentHooks};
use crate::pre_call_step::{PreCall, PreCallSettings, PreCallStep};
use crate::state::ServerState;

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
                get(provider_content::<Catalog, Grants>),
            )
            .route("/v1/files/{*rest}", get(v1_content::<Catalog, Grants>))
            .route("/files/{*rest}", get(files_content::<Catalog, Grants>))
            .with_state(self)
    }
}

impl FileContentState<ConfigCatalog, ConfigGrants> {
    // the MIT proxy has no managed-files hook, so unified ids fail before any database or storage read
    pub(crate) fn production(state: &Arc<ServerState>) -> Arc<Self> {
        let pre_call = Arc::new(PreCallStep::<ContentKey>::standalone(
            PreCallSettings::default(),
        ));
        Arc::new(Self {
            catalog: Some(Arc::new(ConfigCatalog::from_config(&state.config))),
            grants: Arc::new(ConfigGrants),
            opener: Arc::new(ProductionOpener::new(state)),
            hooks: Arc::new(SilentHooks),
            pre_call,
            managed_files: None,
            require_managed_files: state
                .config
                .sections
                .file_upload_options
                .require_managed_files,
            request_body: state.config.sections.request_body,
            limits: ApiLimits::default(),
            detailed_timing: state.config.sections.detailed_timing,
            version: String::from(env!("CARGO_PKG_VERSION")),
        })
    }
}
