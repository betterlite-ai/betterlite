use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

mod tests;

// A miss leaves the resolved key and end-user state absent; only this credential fact enters B2326.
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
