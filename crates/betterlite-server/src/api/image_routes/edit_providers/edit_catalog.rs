use std::sync::Arc;

use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;

// the call's one load of the live cost map, and the resolution context built over its catalog
#[derive(Clone, Copy)]
pub(super) struct EditCatalog<'call> {
    pub(super) snapshot: &'call Arc<CatalogSnapshot>,
    pub(super) resolution: &'call ResolutionContext<'call>,
}
