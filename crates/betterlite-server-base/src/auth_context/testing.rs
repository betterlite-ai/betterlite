use secrecy::SecretString;

use super::{AuthContext, master_key_context};

pub const MASTER_TEXT: &str = "master";

// the route tests' admin caller, shared by every server crate's tests through the testing feature
#[must_use]
#[expect(
    clippy::panic,
    reason = "a test fixture under cfg(any(test, feature)), which clippy's allow-panic-in-tests does not see as test code"
)]
pub fn master_caller() -> AuthContext {
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let Ok(Some(context)) = master_key_context(Some(&master), &master) else {
        panic!("the master key authenticates");
    };
    context
}
