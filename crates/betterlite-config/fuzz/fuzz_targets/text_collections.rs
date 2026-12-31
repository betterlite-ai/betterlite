#![no_main]
use betterlite_config::sections::deployment_request_params::collection_limits::{
    Layout, check_collections,
};
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    let _body = check_collections(bytes, Layout::Body);
    let _envelope = check_collections(bytes, Layout::Envelope);
});
