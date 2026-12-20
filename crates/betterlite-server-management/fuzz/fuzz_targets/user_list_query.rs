#![no_main]

use betterlite_server_management::user_list::query::decode_user_list_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_user_list_query(bytes));
});
