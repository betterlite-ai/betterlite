#![cfg(test)]

use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, VideoHttpConfig as _, VideoLogging, VideoRequestContext,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_prompts::arguments::json::Object;
use http::HeaderMap;

use super::{Failure, Studio};
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn content_requires_lookup() {
    let state = state_for(&empty_config());
    let config = Studio {
        state: &state,
        upload: None,
        headers: Headers::new(),
        overrides: Object::new(),
    };
    let context = VideoRequestContext {
        api_base: "http://localhost",
        litellm_params: &Params::new(),
        headers: &config.headers,
    };
    let input = config.transform_video_content_request("scene", None, context);
    assert!(matches!(input, Err(Failure::Lookup)));
    let reply = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"frame\0two".to_vec(),
    };
    let mut log = VideoLogging::default();
    let data = config
        .transform_video_content_response(&reply, &mut log)
        .unwrap();
    assert_eq!(data, reply.body);
}
