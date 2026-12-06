use super::support::listing_with_one_server;

use crate::mcp::semantic_filter::catalog::ToolCatalog as _;

#[tokio::test]
async fn catalog_lists_every_registry_id_and_its_server_tools() {
    let listing = listing_with_one_server();
    assert_eq!(listing.server_ids().await, vec![String::from("s")]);
    let tools = listing.tools_for_server("s").await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "s-search");
    let missing = listing.tools_for_server("unknown").await;
    assert!(missing.is_empty());
}
