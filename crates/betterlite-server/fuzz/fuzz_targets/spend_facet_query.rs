#![no_main]

use betterlite_server::management::spend_facets::query::decode_spend_facet_query_bytes;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_spend_facet_query_bytes(bytes));
});
