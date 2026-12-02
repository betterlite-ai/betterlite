#![no_main]

use betterlite_server_management::sso_login_entry::query::decode_sso_login_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let query = decode_sso_login_query(bytes);
    drop((
        query.source,
        query.key,
        query.existing_key,
        query.return_to,
        query.user_code,
    ));
});
