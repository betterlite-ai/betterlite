mod tests;

use betterlite_secret_managers::secret_lookup::error::SecretLookupError;

#[derive(Debug, thiserror::Error)]
pub enum RedisSettingsError {
    #[error(transparent)]
    Environment {
        #[from]
        source: betterlite_env::EnvError,
    },
    #[error("Either 'host' or 'url' must be specified for redis.")]
    MissingTarget,
    #[error("REDIS_CLUSTER_NODES is not valid JSON: {source}", source = source)]
    InvalidClusterNodesJson {
        #[source]
        source: serde_json::Error,
    },
    #[error("REDIS_SENTINEL_NODES is not valid JSON: {source}", source = source)]
    InvalidSentinelNodesJson {
        #[source]
        source: serde_json::Error,
    },
    #[error("redis url is not a valid URL: {source}", source = source)]
    InvalidUrl {
        #[source]
        source: url::ParseError,
    },
    #[error("redis url does not support embedding user info")]
    UrlCannotStripUserinfo,
    #[error("AWS ElastiCache IAM Redis authentication requires TLS")]
    AwsIamRequiresTls,
    #[error("AWS ElastiCache IAM Redis authentication requires: {}", missing.join(", "))]
    AwsIamMissingSettings { missing: Vec<String> },
    #[error("redis connection option '{name}' is not recognized")]
    UnknownOption { name: String },
    // the copy holds the values as text, so the message names the variable and never what it read
    #[error("the Redis setting {name} could not be read through the secret manager")]
    SecretRead {
        name: String,
        #[source]
        source: SecretLookupError,
    },
}
