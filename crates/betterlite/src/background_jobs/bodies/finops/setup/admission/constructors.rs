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
use betterlite_logging::registry::catalog::valid_clickhouse_url;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::lifespan::ports::Env;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Construction {
    Ready,
    Invalid,
    Registry,
}

fn zerobus_workspace(env: &Env) -> bool {
    let endpoint = env
        .get("ZEROBUS_SERVER_ENDPOINT")
        .and_then(|url| url.parse::<Uri>().ok());
    let Some(server) = endpoint.filter(|uri| matches!(uri.scheme_str(), Some("http" | "https")))
    else {
        return false;
    };
    let workspace = server.host().and_then(|host| host.split('.').next());
    workspace.is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

fn langfuse(env: &Env) -> Construction {
    let Ok(settings) = LangfuseRaw::default().convert(env) else {
        return Construction::Invalid;
    };
    if check_prompt_cache_ttl(&settings).is_err() {
        return Construction::Invalid;
    }
    match (settings.public_key, settings.secret_key) {
        // With neither credential supplied, the catalog can provide a configured logger.
        (None, None) => Construction::Registry,
        (Some(public), Some(secret))
            if !public.is_empty() && !secret.expose_secret().is_empty() =>
        {
            Construction::Ready
        }
        _ => Construction::Invalid,
    }
}

// Keep the default and registry-only cases exhaustive alongside the environment-dependent constructors.
macro_rules! constructors {
    (
        defaults { $($default:ident),+ $(,)? }
        registry { $($registry:ident),+ $(,)? }
        requires { $($keyed:ident => $key:literal),+ $(,)? }
    ) => {
        pub(super) fn constructible(callback: CallbackName, env: &Env, pointfive_key: bool) -> Construction {
            let present = |name: &str| env.get(name).is_some_and(|value| !value.is_empty());
            let integer = |name: &str| env.get(name).is_none_or(|value| number::<i64>(name, value).is_ok());
            let valid = match callback {
                $(CallbackName::$default)|+ => true,
                $(CallbackName::$registry)|+ => return Construction::Registry,
                CallbackName::DynamicRateLimiter | CallbackName::DynamicRateLimiterV3 => false,
                $(CallbackName::$keyed => present($key),)+
                CallbackName::Focus => FocusSchedule::from_environment(env).is_ok(),
                CallbackName::Mavvrik => integer("MAVVRIK_FOCUS_MAX_ROWS") && FocusSchedule::from_environment(env).is_ok()
                    && env.get("MAVVRIK_FOCUS_FREQUENCY").is_none_or(|value| value.is_empty() || value.eq_ignore_ascii_case("daily")),
                CallbackName::Pointfive => pointfive_key,
                CallbackName::GenericApi => resolve(GenericApiArgs::default(), env, &IndexMap::new()).is_ok(),
                CallbackName::Langsmith => integer("LANGSMITH_BATCH_SIZE"),
                CallbackName::Literalai => integer("LITERAL_BATCH_SIZE"),
                CallbackName::ArizePhoenix => PhoenixConfig::from_env(env).is_ok(),
                CallbackName::Levo => LevoConfig::from_env(env).is_ok(),
                CallbackName::WeaveOtel => WeaveOtelConfig::from_env(env).is_ok(),
                CallbackName::AzureSentinel => SentinelSettings::resolve(&SentinelInit::default(), env).is_ok(),
                CallbackName::AzureStorage => AzureStorageSettings::from_environment(env).is_ok(),
                CallbackName::Langfuse => return langfuse(env),
                CallbackName::Deepeval => present("CONFIDENT_API_KEY")
                    && validate_environment(env.get("LITELM_ENVIRONMENT").map_or("development", String::as_str)).is_ok(),
                CallbackName::GcsPubsub => present("GCS_PUBSUB_PROJECT_ID") && present("GCS_PUBSUB_TOPIC_ID"),
                CallbackName::Lago => ["LAGO_API_KEY", "LAGO_API_BASE", "LAGO_API_EVENT_CODE"].into_iter().all(present),
                CallbackName::Datadog => DatadogSettings::resolve(&DatadogInit::default(), env).is_ok(),
                CallbackName::DatadogLlmObservability => DatadogLlmObsSettings::resolve(&DatadogLlmObsInit::default(), env).is_ok(),
                CallbackName::Zerobus => zerobus_workspace(env)
                    && ["ZEROBUS_WORKSPACE_URL", "ZEROBUS_CLIENT_ID", "ZEROBUS_CLIENT_SECRET"].into_iter().all(present)
                    && env.get("ZEROBUS_TABLE_NAME").is_some_and(|table| table.split('.').count() == 3),
                CallbackName::Clickhouse => env.get(URL_VARIABLE).is_some_and(|value| valid_clickhouse_url(value))
                    && env.get(DATABASE_VARIABLE).is_none_or(|name| name.bytes().all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())),
            };
            if valid { Construction::Ready } else { Construction::Invalid }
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
        GcsBucket, Argilla, Mlflow, Bitbucket, Gitlab,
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
