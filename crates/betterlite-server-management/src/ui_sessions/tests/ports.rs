use secrecy::SecretString;

use crate::password_policy::hashing::{OsSalts, PasswordHasher};
use crate::ui_sessions::ports::PasswordHashing;

// The trait is the route's only way to B786's hasher, so both calls must reach the real implementation.
#[tokio::test]
async fn password_hashing_trait_forwards_to_the_hasher() {
    let hasher = PasswordHasher::new(OsSalts, 1);
    let hashing: &dyn PasswordHashing = &hasher;
    let password = SecretString::from("Tr0ub4dor&3-horse");
    let derived = hashing.hash_password(&password).await.unwrap();
    assert!(derived.starts_with("scrypt:"));
    assert!(hashing.verify_password(&password, &derived).await);
    assert!(
        !hashing
            .verify_password(&SecretString::from("Tr0ub4dor&3-horsf"), &derived)
            .await
    );
}
