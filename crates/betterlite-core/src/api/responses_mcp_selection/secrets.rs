use secrecy::zeroize::Zeroize;
use secrecy::{CloneableSecret, ExposeSecret, SecretBox, SerializableSecret};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;

// the credential text an mcp tool or a parent request carries; SecretBox keeps it out of Debug
#[derive(Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub struct SecretText(String);

impl Zeroize for SecretText {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl CloneableSecret for SecretText {}
impl SerializableSecret for SecretText {}

// a secret-bearing field value: Debug prints the redacted SecretBox, equality compares the text in constant time
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct SecretValue(SecretBox<SecretText>);

impl ExposeSecret<str> for SecretValue {
    fn expose_secret(&self) -> &str {
        self.0.expose_secret().0.as_str()
    }
}

impl PartialEq for SecretValue {
    fn eq(&self, other: &Self) -> bool {
        bool::from(
            self.expose_secret()
                .as_bytes()
                .ct_eq(other.expose_secret().as_bytes()),
        )
    }
}

impl Eq for SecretValue {}

mod tests;
