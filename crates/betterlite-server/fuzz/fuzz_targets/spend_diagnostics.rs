#![no_main]

use betterlite_server::spend::diagnostics::query::{
    DecodedSpendDiagnostics, decode_spend_diagnostics,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Some(DecodedSpendDiagnostics::ChartQuery(query)) = decode_spend_diagnostics(bytes) else {
        return;
    };
    let mut encoded = String::from("chart\n");
    for (key, value) in [
        ("model_group", &query.model_group),
        ("start_date", &query.start_date),
        ("end_date", &query.end_date),
    ] {
        if let Some(text) = value {
            let escaped: String = form_urlencoded::byte_serialize(text.as_bytes()).collect();
            encoded.push_str(key);
            encoded.push('=');
            encoded.push_str(&escaped);
            encoded.push('&');
        }
    }
    let query_text = encoded.trim_end_matches('&');
    assert_eq!(
        decode_spend_diagnostics(query_text.as_bytes()),
        Some(DecodedSpendDiagnostics::ChartQuery(query))
    );
});
