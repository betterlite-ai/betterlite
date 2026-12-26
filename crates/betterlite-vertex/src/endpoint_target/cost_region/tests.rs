#![cfg(test)]

use betterlite_core::cost::recording::VertexRegionNormalizer as _;
use betterlite_models::catalog::BundledCatalog;
use rstest::rstest;

use super::CatalogRegions;

const MODEL: &str = "qwen/qwen3-235b-a22b-instruct-2507-maas";

#[rstest]
#[case::supported(Some("us-south1"), "us-south1")]
#[case::unsupported(Some("europe-west1"), "global")]
#[case::absent(None, "global")]
fn catalog_regions_pick_a_supported_region_from_the_catalog(
    #[case] configured: Option<&str>,
    #[case] expected: &str,
) {
    let catalog = BundledCatalog::default().get();
    let regions = CatalogRegions { catalog: &catalog };
    assert_eq!(regions.region(MODEL, configured), expected);
}
