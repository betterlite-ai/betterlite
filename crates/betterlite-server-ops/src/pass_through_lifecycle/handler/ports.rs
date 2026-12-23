use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_http::error::HttpError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::stream::BoxStream;
use http::header::HeaderMap;
use indexmap::IndexMap;

use crate::custom_headers::custom_headers as build_custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use betterlite_server_base::keepalive_interval::coerce_keepalive_interval;

use super::reply::index_map_of;

pub type SseByteStream = BoxStream<'static, Result<Vec<u8>, HttpError>>;

// ProxyBaseLLMRequestProcessing.get_custom_headers, reduced to the pass-through arguments
pub trait CustomHeaders: Send + Sync {
    fn custom_headers(
        &self,
        auth: &UserAPIKeyAuth,
        call_id: &str,
        api_base: Option<&str>,
    ) -> IndexMap<String, String>;
}

pub struct MergedCustomHeaders {
    pub timing: DetailedTiming,
}

impl CustomHeaders for MergedCustomHeaders {
    fn custom_headers(
        &self,
        auth: &UserAPIKeyAuth,
        call_id: &str,
        api_base: Option<&str>,
    ) -> IndexMap<String, String> {
        let key = KeyHeaderView::from_key(auth).unwrap_or_else(|error| {
            tracing::warn!(%error, "the key's header fields could not be read");
            KeyHeaderView::default()
        });
        let input = CustomHeadersInput {
            key,
            call_id: Some(call_id.to_owned()),
            api_base: api_base.map(str::to_owned),
            model_id: None,
            cache_key: None,
            version: None,
            model_region: None,
            response_cost: None,
            hidden_params: JsonMap::new(),
            fastest_batch: None,
            request_data: JsonMap::new(),
            timeout: None,
            logging: None,
            read_timing_from_logging: true,
            extra: Vec::new(),
        };
        index_map_of(&build_custom_headers(&input, self.timing))
    }
}

// wrap_passthrough_sse_bytes_with_keepalive_pings
pub trait SseKeepalive: Send + Sync {
    fn wrap(
        &self,
        stream: SseByteStream,
        ping_interval_seconds: Option<f64>,
        upstream_headers: &HeaderMap,
    ) -> SseByteStream;
}

// litellm.sse_keepalive_ping_interval_seconds, as the seconds the keepalive port takes
pub(super) fn keepalive_seconds(settings: &assistant_keepalive::Settings) -> Option<f64> {
    // ast-grep-ignore: no-long-names
    let setting = settings.sse_keepalive_ping_interval_seconds.as_ref()?;
    let duration = coerce_keepalive_interval(Some(setting))?;
    Some(duration.as_secs_f64())
}
