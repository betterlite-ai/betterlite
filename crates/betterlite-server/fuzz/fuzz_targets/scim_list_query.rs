#![no_main]

use betterlite_server::scim_directory_reads::query::{SCIM_MAX_PAGE_SIZE, decode_scim_list_query};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Ok(decoded) = decode_scim_list_query(bytes) else {
        return;
    };
    assert!(decoded.start_index >= 1);
    let (offset, limit) = decoded.window();
    assert_eq!(
        offset,
        i64::try_from(decoded.start_index.saturating_sub(1)).unwrap_or(i64::MAX)
    );
    assert_eq!(
        limit,
        i64::try_from(decoded.count.min(SCIM_MAX_PAGE_SIZE)).unwrap_or(i64::MAX)
    );
    assert!((0..=100).contains(&limit));
});
