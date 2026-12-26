#![no_main]

use std::collections::BTreeMap;

use betterlite_config::sections::policy_engine::decode_policy_settings;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _settings = decode_policy_settings(bytes, &BTreeMap::<String, String>::new());
});
