#![no_main]

use betterlite_models::cloudzero_endpoints::{
    CloudZeroExportRequest, CloudZeroInitRequest, CloudZeroSettingsUpdate,
};
use betterlite_server_spend::finops::cloudzero_routes::body::decode_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    let _init = decode_body::<CloudZeroInitRequest>(body);
    let _update = decode_body::<CloudZeroSettingsUpdate>(body);
    let _export = decode_body::<CloudZeroExportRequest>(body);
});
