#![no_main]

use betterlite_auth::saml_signature::document;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _parsed = document::parse(bytes);
    let _assertion = document::parse_assertion(bytes);
});
