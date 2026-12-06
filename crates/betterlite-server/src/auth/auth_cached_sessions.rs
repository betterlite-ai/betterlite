use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

mod tests;
pub(crate) fn session(presented: Option<&SecretString>, master: Option<&SecretString>) -> bool {
    let (Some(key), Some(configured)) = (presented, master) else {
        return false;
    };
    bool::from(
        key.expose_secret()
            .as_bytes()
            .ct_eq(configured.expose_secret().as_bytes()),
    )
}
