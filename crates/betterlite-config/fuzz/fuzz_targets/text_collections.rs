#![no_main]
use betterlite_config::sections::deployment_request_params::collection_limits::Layout;
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    let _body = Layout::BODY.check(bytes);
    let _envelope = Layout::ENVELOPE.check(bytes);
});
