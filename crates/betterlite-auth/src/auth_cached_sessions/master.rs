use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

// secrets.compare_digest for the two strings; a missing master key never matches
#[must_use]
pub fn is_valid(presented: &SecretString, master_key: Option<&SecretString>) -> bool {
    let Some(configured) = master_key else {
        return false;
    };
    bool::from(
        presented
            .expose_secret()
            .as_bytes()
            .ct_eq(configured.expose_secret().as_bytes()),
    )
}
