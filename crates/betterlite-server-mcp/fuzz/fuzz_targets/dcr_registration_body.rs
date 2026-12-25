#![no_main]

use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::dcr_flows::persisted::registration_from_json;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let Ok(value) = serde_json::from_str::<Json>(text) else {
        return;
    };
    let _registration = registration_from_json(&value);
});
