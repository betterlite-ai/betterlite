#![no_main]

use betterlite_server_management::tag_reads::decode::decode_tag_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_tag_query(bytes));
});
