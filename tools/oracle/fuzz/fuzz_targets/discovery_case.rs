#![no_main]

use std::path::Path;

use betterlite_oracle::case::decode_case;
use betterlite_oracle_runner::mock::MAX_BODY;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if bytes.len() <= MAX_BODY {
        let _result = decode_case(Path::new("discovery.yaml"), bytes);
    }
});
