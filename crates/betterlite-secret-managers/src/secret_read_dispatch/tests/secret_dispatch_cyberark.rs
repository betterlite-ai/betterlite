use crate::secret_read_dispatch::get_secret_from_manager;
use crate::secret_types::KeyManagementSystem;

mod http;
mod reader;
mod socket;

use super::support::{assert_secret, cyberark_client, empty_environment, reader_fake};

#[tokio::test]
async fn cyberark_returns_the_secret() {
    let fake = reader_fake(Some("cyberark-value"));
    let client = cyberark_client(&fake);
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::Cyberark),
        "db/password",
        None,
        &empty_environment(),
    )
    .await;
    assert_secret(result, "cyberark-value");
    assert_eq!(fake.names(), ["db/password"]);
}
