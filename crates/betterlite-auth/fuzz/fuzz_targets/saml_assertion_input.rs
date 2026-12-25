#![no_main]

use betterlite_auth::saml_assertion::decode::{decode_saml_post, decode_saml_response};
use betterlite_auth::saml_signature::document;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Ok(form) = decode_saml_post(bytes) else {
        return;
    };
    if let Some(value) = form.get("SAMLResponse")
        && let Ok(xml) = decode_saml_response(value)
    {
        drop(document::parse(&xml));
    }
});
