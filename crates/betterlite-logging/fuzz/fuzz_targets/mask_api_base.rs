#![no_main]

use std::str;

use betterlite_logging::logging_pre_post::masking::mask_api_base;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(base) = str::from_utf8(bytes) {
        let masked = mask_api_base(base);
        assert_eq!(
            masked.split_once('#').map(|(_, fragment)| fragment),
            base.split_once('#').map(|(_, fragment)| fragment)
        );
    }
});
