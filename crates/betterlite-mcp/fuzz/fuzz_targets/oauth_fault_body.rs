#![no_main]

use betterlite_mcp::faults::classify::{
    RejectedReply, classify_dcr_rejection, classify_token_rejection,
};
use betterlite_mcp::faults::types::CredentialSource;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &str| {
    let reply = RejectedReply { status: 401, body };
    let _token = classify_token_rejection(reply, CredentialSource::GatewayStored, "fuzz");
    let _registration = classify_dcr_rejection(reply, "fuzz");
});
