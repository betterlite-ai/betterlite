#![no_main]

use betterlite_auth::saml_signature::document;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(document::parse(bytes));
    drop(document::parse_assertion(bytes));
});
