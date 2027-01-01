use super::super::transport::RecordingClient;
use std::sync::Arc;

use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;

// The pricing inputs and the attempt that receives the adapter's price headers.
#[derive(Clone, Copy)]
pub(super) struct EditCatalog<'call> {
    pub(super) client: &'call RecordingClient,
    pub(super) snapshot: &'call Arc<CatalogSnapshot>,
    pub(super) resolution: &'call ResolutionContext<'call>,
}
