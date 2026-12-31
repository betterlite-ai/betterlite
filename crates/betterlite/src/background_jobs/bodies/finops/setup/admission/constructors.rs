use axum::http::Uri;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::focus_export_schedule::Settings as FocusSchedule;
use betterlite_config::sections::langfuse_settings::Raw as LangfuseRaw;
use betterlite_env::number;
use betterlite_logging::azure_sentinel_logging::settings::{SentinelInit, SentinelSettings};
use betterlite_logging::azure_storage_logging::settings::AzureStorageSettings;
use betterlite_logging::clickhouse::clickhouse_logging::settings::{
    DATABASE_VARIABLE, URL_VARIABLE,
};
use betterlite_logging::datadog_llm_observability::settings::{
    DatadogLlmObsInit, DatadogLlmObsSettings,
};
use betterlite_logging::datadog_logging::settings::{DatadogInit, DatadogSettings};
use betterlite_logging::deepeval::deepeval_logging::environment::validate_environment;
use betterlite_logging::generic_api_logger::generic_settings::{GenericApiArgs, resolve};
use betterlite_logging::langfuse_settings::export::check_prompt_cache_ttl;
use betterlite_logging::otel::integrations::levo_settings::LevoConfig;
use betterlite_logging::otel::integrations::phoenix_settings::PhoenixConfig;
use betterlite_logging::otel::integrations::weave_settings::WeaveOtelConfig;
use indexmap::IndexMap;

use crate::lifespan::ports::Env;

// Keep the default and registry-only cases exhaustive alongside the environment-dependent constructors.
macro_rules! constructors {
    (
        defaults { $($default:ident),+ $(,)? }
        registry { $($registry:ident),+ $(,)? }
        requires { $($keyed:ident => $key:literal),+ $(,)? }
    ) => {
        pub(super) fn constructible(callback: CallbackName, env: &Env, pointfive_key: bool) -> bool {
            let present = |name: &str| env.get(name).is_some_and(|value| !value.is_empty());
            let integer = |name: &str| env.get(name).is_none_or(|value| number::<i64>(name, value).is_ok());
            match callback {
                $(CallbackName::$default)|+ => true,
                $(CallbackName::$registry)|+ => false,
                $(CallbackName::$keyed => present($key),)+
                CallbackName::Focus => FocusSchedule::from_environment(env).is_ok(),
                CallbackName::Mavvrik => {
                    let frequency = env.get("MAVVRIK_FOCUS_FREQUENCY");
                    frequency.is_none_or(|value| value.is_empty() || value.eq_ignore_ascii_case("daily"))
                        && integer("MAVVRIK_FOCUS_MAX_ROWS")
                        && FocusSchedule::from_environment(env).is_ok()
                }
                CallbackName::Pointfive => pointfive_key,
                CallbackName::GenericApi => resolve(GenericApiArgs::default(), env, &IndexMap::new()).is_ok(),
                CallbackName::Langsmith => integer("LANGSMITH_BATCH_SIZE"),
                CallbackName::Literalai => integer("LITERAL_BATCH_SIZE"),
                CallbackName::ArizePhoenix => PhoenixConfig::from_env(env).is_ok(),
                CallbackName::Levo => LevoConfig::from_env(env).is_ok(),
                CallbackName::WeaveOtel => WeaveOtelConfig::from_env(env).is_ok(),
                CallbackName::AzureSentinel => SentinelSettings::resolve(&SentinelInit::default(), env).is_ok(),
                CallbackName::AzureStorage => AzureStorageSettings::from_environment(env).is_ok(),
                CallbackName::Langfuse => present("LANGFUSE_PUBLIC_KEY") && present("LANGFUSE_SECRET_KEY")
                    && LangfuseRaw::default().convert(env).is_ok_and(|settings| check_prompt_cache_ttl(&settings).is_ok()),
                CallbackName::Deepeval => {
                    let environment = env.get("LITELM_ENVIRONMENT").map_or("development", String::as_str);
                    validate_environment(environment).is_ok() && present("CONFIDENT_API_KEY")
                }
                CallbackName::GcsPubsub => present("GCS_PUBSUB_PROJECT_ID") && present("GCS_PUBSUB_TOPIC_ID"),
                CallbackName::Lago => ["LAGO_API_KEY", "LAGO_API_BASE", "LAGO_API_EVENT_CODE"].into_iter().all(present),
                CallbackName::Datadog => DatadogSettings::resolve(&DatadogInit::default(), env).is_ok(),
                CallbackName::DatadogLlmObservability => {
                    DatadogLlmObsSettings::resolve(&DatadogLlmObsInit::default(), env).is_ok()
                }
                CallbackName::Zerobus => {
                    let server = env.get("ZEROBUS_SERVER_ENDPOINT").and_then(|url| url.parse::<Uri>().ok());
                    let web = server.filter(|endpoint| matches!(endpoint.scheme_str(), Some("http" | "https")));
                    let workspace = web.as_ref().and_then(Uri::host).and_then(|host| host.split('.').next());
                    workspace.is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
                        && ["ZEROBUS_WORKSPACE_URL", "ZEROBUS_CLIENT_ID", "ZEROBUS_CLIENT_SECRET"]
                            .into_iter()
                            .all(present)
                        && env.get("ZEROBUS_TABLE_NAME").is_some_and(|table| table.split('.').count() == 3)
                }
                // NativeTraceStorage checks the raw database name before opening its HTTP connection.
                CallbackName::Clickhouse => {
                    let identifier = |name: &String| {
                        !name.is_empty() && name.bytes().all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
                    };
                    let endpoint = env.get(URL_VARIABLE).and_then(|text| text.parse::<Uri>().ok());
                    env.get(DATABASE_VARIABLE).is_none_or(identifier)
                        && endpoint.is_some_and(|parsed| {
                            matches!(parsed.scheme_str(), Some("http" | "https")) && parsed.host().is_some()
                        })
                }
            }
        }
    };
}

constructors! {
    defaults {
        Cloudzero, Otel, Prometheus, AnthropicCacheControlHook, VectorStorePreCallHook, LitellmAgent,
        Dotprompt, Arize, Agentops, DatadogMetrics, Galileo, Opik, LangfuseOtel, Pagerduty, Humanloop,
        ResendEmail, SendgridEmail, SmtpEmail, S3V2, AwsSqs, Newrelic,
    }
    registry {
        DynamicRateLimiter, DynamicRateLimiterV3, GcsBucket, Argilla, Mlflow, Bitbucket, Gitlab,
        Vantage, CompressionInterception, Sentry, Slack, Traceloop, Athina, Helicone, Lunary,
        Promptlayer, Dynamodb, S3, Wandb, Supabase, Greenscale, DatadogCostManagement,
        SampleCallback, Rubrik, Sumologic, QualifireEval, Ramp,
    }
    requires {
        Openmeter => "OPENMETER_API_KEY", Posthog => "POSTHOG_API_KEY",
        Braintrust => "BRAINTRUST_API_KEY", Logfire => "LOGFIRE_TOKEN",
        Langtrace => "LANGTRACE_API_KEY", Signoz => "SIGNOZ_INGESTION_ENDPOINT",
    }
}
