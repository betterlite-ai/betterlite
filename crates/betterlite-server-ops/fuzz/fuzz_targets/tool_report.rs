#![no_main]

use betterlite_server_ops::tool_reports::decode::decode_tool_report;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_tool_report(bytes));
});
