#![cfg(test)]

use secrecy::zeroize::Zeroize as _;

use super::SecretText;

// the SecretBox wipes the text through this impl, so a no-op would leave the credential readable
#[test]
fn secret_text_zeroizes() {
    let mut secret = SecretText(String::from("Bearer sk-request"));
    secret.zeroize();
    assert!(secret.0.bytes().all(|byte| byte == 0));
}
