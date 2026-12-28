#![no_main]

use betterlite_server_spend::finops::vantage_exports::{Operation, decode_vantage_export_body};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _preview = decode_vantage_export_body(Operation::Preview, bytes);
    let _export = decode_vantage_export_body(Operation::Export, bytes);
});
