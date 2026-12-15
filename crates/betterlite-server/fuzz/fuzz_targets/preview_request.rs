#![cfg_attr(not(test), no_main)]

#[path = "preview_request/tests.rs"]
mod tests;

#[cfg(not(test))]
use betterlite_server_ops::attachment_impact::request::decode_impact_request;
#[cfg(not(test))]
use betterlite_server_ops::template_preview::request::decode_template_test;
#[cfg(not(test))]
use libfuzzer_sys::fuzz_target;

#[cfg(not(test))]
fuzz_target!(|bytes: &[u8]| {
    let _impact = decode_impact_request(bytes);
    let _template = decode_template_test(bytes);
});
