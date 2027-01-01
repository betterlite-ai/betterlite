use crate::secret_read_dispatch::get_secret_from_manager;
use crate::secret_types::KeyManagementSystem;

mod http;
mod reader;
mod socket;
mod tls;

use super::support::{assert_secret, empty_environment, reader_fake, vault_client};

#[tokio::test]
async fn vault_returns_the_secret() {
    let fake = reader_fake(Some("vault-value"));
    let client = vault_client(&fake);
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::HashicorpVault),
        "kv/myapp/config",
        None,
        &empty_environment(),
    )
    .await;
    assert_secret(result, "vault-value");
    assert_eq!(fake.names(), ["kv/myapp/config"]);
}
