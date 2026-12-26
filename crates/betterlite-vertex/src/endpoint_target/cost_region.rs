use betterlite_core::cost::recording::VertexRegionNormalizer;
use betterlite_models::catalog::ModelCatalog;

use crate::endpoint_target::region::select_region;

mod tests;

// Borrowed for one call, so a cost map reload never leaves a stale catalog behind.
pub struct CatalogRegions<'catalog> {
    pub catalog: &'catalog ModelCatalog,
}

impl VertexRegionNormalizer for CatalogRegions<'_> {
    fn region(&self, model: &str, configured: Option<&str>) -> String {
        select_region(self.catalog, model, configured).region
    }
}
