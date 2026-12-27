#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::EnumString, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum HookName {
    // compression_interception stays out, since B9821's SDK callback list builds it
    DynamicRateLimiter,
    DynamicRateLimiterV3,
    AnthropicCacheControlHook,
    VectorStorePreCallHook,
    DetectPromptInjection,
    AzureContentSafety,
    LakeraPromptInjection,
    AporiaPromptInjection,
    Presidio,
    // the PrometheusLogger litellm.callbacks holds also runs the proxy failure hook
    Prometheus,
    BatchRedisRequests,
}
