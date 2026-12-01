use std::sync::Arc;

use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::vector_file_routes::state::VectorFileRoutesState;

// The read routes' state, plus the request-body decode the two body-carrying mutations run before it
pub struct VectorFileMutationRoutesState<Catalog, Grants> {
    pub files: Arc<VectorFileRoutesState<Catalog, Grants>>,
    pub request_body: Settings,
    pub limits: ApiLimits,
}
