#![cfg(test)]

use secrecy::SecretString;

use super::session;

// A cache miss has no resolved token, so the only answer the slot derives is the constant-time master comparison.
#[test]
fn cached_session_miss_constant_time_master() {
    let master = SecretString::from("sk-master".to_owned());
    let same = SecretString::from("sk-master".to_owned());
    let other = SecretString::from("sk-masteR".to_owned());
    let empty = SecretString::from(String::new());
    assert!(session(Some(&same), Some(&master)));
    assert!(!session(Some(&other), Some(&master)));
    assert!(!session(Some(&empty), Some(&master)));
    assert!(!session(None, Some(&master)));
    assert!(!session(Some(&same), None));
    assert!(!session(None, None));
}
