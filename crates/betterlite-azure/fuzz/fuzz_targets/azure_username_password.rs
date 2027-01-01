#![no_main]

use betterlite_azure::azure_username_password::transport::GrantReply;
use libfuzzer_sys::fuzz_target;
use secrecy::SecretSlice;

fuzz_target!(|bytes: &[u8]| {
    let mut reply = GrantReply {
        retry_after: None,
        status: 403,
        content_type: None,
        body: SecretSlice::from(bytes.to_vec()),
    };
    let _token = reply.decode("client", 0);
    if let Ok(header) = str::from_utf8(bytes) {
        reply.content_type = Some(header.to_owned());
        reply.body = SecretSlice::from(br#"{"error":"invalid_grant"}"#.to_vec());
        let _response = reply.decode("client", 0);
        reply.retry_after = reply.content_type.take();
        let _throttle = reply.throttle_seconds();
    }
});
