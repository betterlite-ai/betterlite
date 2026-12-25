#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::image_routes::decode_image_routes;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_image_routes(body, &ApiLimits::default()));
});
