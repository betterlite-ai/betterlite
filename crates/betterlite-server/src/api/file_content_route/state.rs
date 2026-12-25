use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;

use super::ports::{CatalogSlot, ContentHooks, ContentOpener};
use crate::pre_call::step_port::PreCall;

pub(crate) struct FileContentState<Catalog, Grants> {
    pub(crate) catalog: Arc<dyn CatalogSlot<Catalog>>,
    pub(crate) grants: Arc<Grants>,
    pub(crate) opener: Arc<dyn ContentOpener>,
    pub(crate) hooks: Arc<dyn ContentHooks>,
    pub(crate) pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) managed_files: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub(crate) require_managed_files: bool,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) limits: ApiLimits,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) version: String,
}
