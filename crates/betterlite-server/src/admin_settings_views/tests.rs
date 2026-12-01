#![cfg(test)]

mod denial;
mod support;

use axum::http::StatusCode;
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rstest::rstest;
use rust_decimal::Decimal;

use self::support::{
    Harness, default_args, entries, find, harness, harness_with_store_row,
    harness_without_database, json, key_caller, key_with, master, parsed, platform_admin,
    platform_viewer, send,
};
use super::ports::AlertingArgsSource as _;
use crate::auth::auth_identity::AuthContext;
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::proxy_logging::state::{ProxyLoggingUpdate, values};
use crate::proxy_logging::testing::proxy_logging;

const UNAUTHORIZED_BODY: &str = r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#;
const INTERNAL_BODY: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const ARG_NAMES: [&str; 15] = [
    "slack_alerting",
    "daily_report_frequency",
    "report_check_interval",
    "budget_alert_ttl",
    "outage_alert_ttl",
    "region_outage_alert_ttl",
    "minor_outage_alert_threshold",
    "major_outage_alert_threshold",
    "max_outage_alert_list_size",
    "daily_spend_per_user_threshold",
    "monthly_spend_per_user_threshold",
    "spend_anomaly_multiplier",
    "spend_anomaly_baseline_days",
    "spend_anomaly_min_spend",
    "user_spend_check_interval",
];

#[tokio::test]
async fn oneshot_model_settings_requires_authentication() {
    let harness = harness("{}");
    let (status, body) = send(&harness, None, "/model/settings").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, UNAUTHORIZED_BODY);
}

#[tokio::test]
async fn oneshot_model_settings_lists_every_provider_in_litellm_order() {
    let harness = harness("{}");
    let (status, body) = send(&harness, Some(master()), "/model/settings").await;
    assert_eq!(status, StatusCode::OK);
    let providers = entries(&body);
    assert_eq!(providers.len(), 165_usize);
    let names: Vec<&str> = providers
        .iter()
        .map(|provider| provider["name"].as_str().expect("a provider name"))
        .collect();
    assert_eq!(
        names[..8].to_vec(),
        vec![
            "openai",
            "chatgpt",
            "openai_like",
            "jina_ai",
            "xai",
            "zai",
            "custom_openai",
            "text-completion-openai",
        ]
    );
    assert_eq!(names.last().copied(), Some("gdc"));
    assert!(
        [
            "abliteration",
            "llamagate",
            "gmi",
            "sarvam",
            "aihubmix",
            "crusoe",
            "empiriolabs",
            "veniceai",
        ]
        .iter()
        .all(|excluded| !names.contains(excluded))
    );
}

#[tokio::test]
async fn oneshot_model_settings_gives_the_databricks_field_list() {
    let harness = harness("{}");
    let (status, body) = send(&harness, Some(master()), "/model/settings").await;
    assert_eq!(status, StatusCode::OK);
    let providers = entries(&body);
    assert_eq!(
        find(&providers, "name", "databricks")["fields"],
        json!([
            {
                "field_name": "api_key",
                "field_type": "string",
                "field_description": "Your Databricks API Key.",
                "field_value": "dapi..."
            },
            {
                "field_name": "api_base",
                "field_type": "string",
                "field_description": "Your Databricks API Base.",
                "field_value": "https://adb-.."
            }
        ])
    );
}

#[tokio::test]
async fn oneshot_model_settings_gives_the_ollama_field_list() {
    let harness = harness("{}");
    let (status, body) = send(&harness, Some(master()), "/model/settings").await;
    assert_eq!(status, StatusCode::OK);
    let providers = entries(&body);
    assert_eq!(
        find(&providers, "name", "ollama")["fields"],
        json!([
            {
                "field_name": "base_url",
                "field_type": "string",
                "field_description": "Your Ollama API Base",
                "field_value": "http://10.10.11.249:11434"
            }
        ])
    );
}

#[tokio::test]
async fn oneshot_model_settings_gives_the_azure_ai_field_list() {
    let harness = harness("{}");
    let (status, body) = send(&harness, Some(master()), "/model/settings").await;
    assert_eq!(status, StatusCode::OK);
    let providers = entries(&body);
    assert_eq!(
        find(&providers, "name", "azure_ai")["fields"],
        json!([
            {
                "field_name": "api_key",
                "field_type": "string",
                "field_description": "Your Azure AI Studio API Key.",
                "field_value": "zEJ..."
            },
            {
                "field_name": "api_base",
                "field_type": "string",
                "field_description": "Your Azure AI Studio API Base.",
                "field_value": "https://Mistral-serverless."
            }
        ])
    );
}

#[tokio::test]
async fn oneshot_model_settings_gives_openai_an_empty_field_list() {
    let harness = harness("{}");
    let (status, body) = send(&harness, Some(master()), "/model/settings").await;
    assert_eq!(status, StatusCode::OK);
    let providers = entries(&body);
    assert_eq!(find(&providers, "name", "openai")["fields"], json!([]));
}

#[tokio::test]
async fn oneshot_alerting_settings_requires_authentication() {
    let harness = harness_without_database("{}");
    let (status, body) = send(&harness, None, "/alerting/settings").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, UNAUTHORIZED_BODY);
}

#[tokio::test]
async fn oneshot_alerting_settings_refuses_without_a_database() {
    let harness = harness_without_database("{}");
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parsed(&body)["detail"]["error"].as_str(),
        Some(CommonProxyErrors::DbNotConnectedError.as_str())
    );
}

#[tokio::test]
async fn oneshot_alerting_settings_refuses_the_database_before_the_admin_view() {
    let harness = harness_without_database("{}");
    let (status, body) = send(
        &harness,
        Some(key_with("internal_user")),
        "/alerting/settings",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parsed(&body)["detail"]["error"].as_str(),
        Some(CommonProxyErrors::DbNotConnectedError.as_str())
    );
}

#[rstest]
#[case::key_role(key_with("internal_user"))]
#[case::fallback_role(key_caller("{}"))]
#[tokio::test]
async fn oneshot_alerting_settings_refuses_a_caller_without_admin_view(#[case] who: AuthContext) {
    let harness = harness("{}");
    harness.rows.set_row(json!({"alerting": ["slack"]}));
    let (status, body) = send(&harness, Some(who), "/alerting/settings").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parsed(&body)["detail"]["error"],
        json!("Admin-only endpoint. Not allowed to access this., your role=internal_user")
    );
    assert!(harness.rows.requested().is_empty());
}

#[rstest]
#[case::master(master())]
#[case::platform_admin(platform_admin())]
#[case::platform_viewer(platform_viewer())]
#[case::proxy_admin_key(key_with("proxy_admin"))]
#[case::proxy_admin_viewer_key(key_with("proxy_admin_viewer"))]
#[tokio::test]
async fn oneshot_alerting_settings_allows_the_admin_view_roles(#[case] who: AuthContext) {
    let harness = harness("{}");
    let (status, body) = send(&harness, Some(who), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn live_alerting_harness() -> Harness {
    let harness =
        harness(r#"{"alerting": ["slack"], "alerting_args": {"report_check_interval": 60}}"#);
    harness.rows.set_row(
        json!({"alerting": ["slack"], "alerting_args": {"report_check_interval": 60, "budget_alert_ttl": 120}}),
    );
    let mut live = default_args();
    live.report_check_interval = 77;
    live.budget_alert_ttl = 999;
    live.spend_anomaly_multiplier = Decimal::new(25, 1);
    harness.alerting.set(live);
    harness
}

// every live field gets its own value, unlike its default and unlike every other field's, so a swapped arg mapping shows
fn distinct_alerting_harness() -> Harness {
    let harness = harness(
        r#"{"alerting": ["slack"], "alerting_args": {"report_check_interval": 60, "outage_alert_ttl": 30, "spend_anomaly_baseline_days": 3}}"#,
    );
    harness.rows.set_row(
        json!({"alerting": ["slack"], "alerting_args": {"budget_alert_ttl": 120, "max_outage_alert_list_size": 2}}),
    );
    let mut live = default_args();
    live.daily_report_frequency = 11_111;
    live.report_check_interval = 222;
    live.budget_alert_ttl = 33_333;
    live.outage_alert_ttl = 444;
    live.region_outage_alert_ttl = 555;
    live.minor_outage_alert_threshold = 66;
    live.major_outage_alert_threshold = 77;
    live.max_outage_alert_list_size = 88;
    live.daily_user_spend_threshold = Some(Decimal::new(125, 2));
    live.monthly_user_spend_threshold = Some(Decimal::new(225, 2));
    live.spend_anomaly_multiplier = Decimal::new(45, 1);
    live.spend_anomaly_baseline_days = 9;
    live.spend_anomaly_min_spend = Decimal::new(115, 1);
    live.user_spend_check_interval = 7_200;
    harness.alerting.set(live);
    harness
}

#[tokio::test]
async fn oneshot_alerting_settings_lists_slack_alerting_then_the_allowed_args() {
    let harness = live_alerting_harness();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(harness.rows.requested(), vec![GENERAL_SETTINGS.to_owned()]);
    let listed = entries(&body);
    assert_eq!(listed.len(), 15_usize);
    let names: Vec<&str> = listed
        .iter()
        .map(|item| item["field_name"].as_str().expect("a field name"))
        .collect();
    assert_eq!(names, ARG_NAMES);
}

#[tokio::test]
async fn oneshot_alerting_settings_reports_the_slack_alerting_field() {
    let harness = live_alerting_harness();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    let slack = find(&listed, "field_name", "slack_alerting");
    assert_eq!(slack["field_type"], json!("Boolean"));
    assert_eq!(
        slack["field_description"],
        json!(
            "Enable slack alerting for monitoring proxy in production: llm outages, budgets, spend tracking failures."
        )
    );
    assert_eq!(slack["field_value"], json!(true));
    assert_eq!(slack["stored_in_db"], json!(true));
    assert_eq!(slack["field_default_value"], json!(null));
    assert_eq!(slack["premium_field"], json!(false));
    assert_eq!(slack["nested_fields"], json!(null));
    assert_eq!(slack["field_options"], json!(null));
    assert_eq!(slack["field_tab"], json!(null));
    assert_eq!(slack["source"], json!("config"));
    assert_eq!(slack["editable"], json!(true));
}

#[tokio::test]
async fn oneshot_alerting_settings_reports_the_integer_args_value_source_and_default() {
    let harness = live_alerting_harness();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);

    let daily = find(&listed, "field_name", "daily_report_frequency");
    assert_eq!(daily["field_type"], json!("Integer"));
    assert_eq!(daily["field_value"], json!(43200));
    assert_eq!(daily["stored_in_db"], json!(false));
    assert_eq!(daily["field_default_value"], json!(43200));
    assert_eq!(daily["source"], json!("default"));
    assert_eq!(daily["premium_field"], json!(false));

    let report = find(&listed, "field_name", "report_check_interval");
    assert_eq!(report["field_type"], json!("Integer"));
    assert_eq!(report["field_value"], json!(77));
    assert_eq!(report["stored_in_db"], json!(true));
    assert_eq!(report["field_default_value"], json!(300));
    assert_eq!(report["source"], json!("config"));

    let budget = find(&listed, "field_name", "budget_alert_ttl");
    assert_eq!(budget["field_value"], json!(999));
    assert_eq!(budget["field_default_value"], json!(86400));
    assert_eq!(budget["stored_in_db"], json!(true));
    assert_eq!(budget["source"], json!("default"));

    let outage = find(&listed, "field_name", "outage_alert_ttl");
    assert_eq!(outage["field_value"], json!(60));
    assert_eq!(outage["stored_in_db"], json!(false));
    assert_eq!(outage["source"], json!("default"));
}

#[tokio::test]
async fn oneshot_alerting_settings_reports_the_float_args_and_their_defaults() {
    let harness = live_alerting_harness();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);

    let region = find(&listed, "field_name", "region_outage_alert_ttl");
    assert_eq!(region["field_type"], json!("Integer"));
    assert_eq!(region["premium_field"], json!(true));
    assert_eq!(region["source"], json!("default"));

    let major = find(&listed, "field_name", "major_outage_alert_threshold");
    assert_eq!(
        major["field_description"],
        json!(
            "The number of errors that countas a model/region major outage. ('400' error code is not counted)."
        )
    );
    assert_eq!(major["field_default_value"], json!(10));

    let multiplier = find(&listed, "field_name", "spend_anomaly_multiplier");
    assert_eq!(multiplier["field_type"], json!("Float"));
    assert_eq!(multiplier["field_value"], json!(2.5));
    assert_eq!(multiplier["field_default_value"], json!(3.0));

    let minor = find(&listed, "field_name", "minor_outage_alert_threshold");
    assert_eq!(minor["field_value"], json!(5));
    assert_eq!(minor["premium_field"], json!(false));
}

#[tokio::test]
async fn oneshot_alerting_settings_reports_the_unset_spend_thresholds_as_unset() {
    let harness = live_alerting_harness();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);

    let daily_spend = find(&listed, "field_name", "daily_spend_per_user_threshold");
    assert_eq!(daily_spend["field_type"], json!("Float"));
    assert_eq!(daily_spend["field_value"], json!(null));
    assert_eq!(daily_spend["field_default_value"], json!(null));
    assert_eq!(daily_spend["stored_in_db"], json!(false));
    assert_eq!(daily_spend["source"], json!("unset"));

    assert_eq!(
        find(&listed, "field_name", "monthly_spend_per_user_threshold")["source"],
        json!("unset")
    );
}

// LiteLLM's allowed_args row for each field: name, type, description, live value, default, stored, source, premium
#[rstest]
#[case::daily_report_frequency(("daily_report_frequency", "Integer", "Frequency of receiving deployment latency/failure reports. Default is 12hours. Value is in seconds.", "11111", "43200", false, "default", false))]
#[case::report_check_interval(("report_check_interval", "Integer", "Frequency of checking cache if report should be sent. Background process. Default is once per hour. Value is in seconds.", "222", "300", false, "config", false))]
#[case::budget_alert_ttl(("budget_alert_ttl", "Integer", "Cache ttl for budgets alerts. Prevents spamming same alert, each time budget is crossed. Value is in seconds.", "33333", "86400", true, "default", false))]
#[case::outage_alert_ttl(("outage_alert_ttl", "Integer", "Cache ttl for model outage alerts. Sets time-window for errors. Default is 1 minute. Value is in seconds.", "444", "60", false, "config", false))]
#[case::region_outage_alert_ttl(("region_outage_alert_ttl", "Integer", "Cache ttl for provider-region based outage alerts. Alert sent if 2+ models in same region report errors. Sets time-window for errors. Default is 1 minute. Value is in seconds.", "555", "60", false, "default", true))]
#[case::minor_outage_alert_threshold(("minor_outage_alert_threshold", "Integer", "The number of errors that count as a model/region minor outage. ('400' error code is not counted).", "66", "5", false, "default", false))]
#[case::major_outage_alert_threshold(("major_outage_alert_threshold", "Integer", "The number of errors that countas a model/region major outage. ('400' error code is not counted).", "77", "10", false, "default", false))]
#[case::max_outage_alert_list_size(("max_outage_alert_list_size", "Integer", "Maximum number of errors to store in cache. For a given model/region. Prevents memory leaks.", "88", "10", true, "default", false))]
#[case::daily_spend_per_user_threshold(("daily_spend_per_user_threshold", "Float", "Alert when a user's spend for the current day (UTC) crosses this USD amount. Off by default.", "1.25", "null", false, "unset", false))]
#[case::monthly_spend_per_user_threshold(("monthly_spend_per_user_threshold", "Float", "Alert when a user's spend for the current calendar month (UTC) crosses this USD amount. Off by default.", "2.25", "null", false, "unset", false))]
#[case::spend_anomaly_multiplier(("spend_anomaly_multiplier", "Float", "Flag a user's spend as anomalous when today's spend exceeds this multiple of their trailing daily average.", "4.5", "3.0", false, "default", false))]
#[case::spend_anomaly_baseline_days(("spend_anomaly_baseline_days", "Integer", "Number of trailing days used to compute a user's daily average spend for anomaly detection.", "9", "7", false, "config", false))]
#[case::spend_anomaly_min_spend(("spend_anomaly_min_spend", "Float", "Minimum spend (USD) a user must reach today before an anomaly alert can fire. Reduces false positives.", "11.5", "10.0", false, "default", false))]
#[case::user_spend_check_interval(("user_spend_check_interval", "Integer", "How often (in seconds) to check per-user spend thresholds and anomalies. Default is hourly.", "7200", "3600", false, "default", false))]
#[tokio::test]
async fn oneshot_alerting_settings_reports_every_allowed_arg_with_its_table_row(
    #[case] expected: (&str, &str, &str, &str, &str, bool, &str, bool),
) {
    let harness = distinct_alerting_harness();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    let (name, field_type, description, value, default, stored, source, premium) = expected;
    let arg = find(&listed, "field_name", name);
    assert_eq!(arg["field_type"], JsonValue::from(field_type));
    assert_eq!(arg["field_description"], JsonValue::from(description));
    assert_eq!(arg["field_value"].to_string(), value);
    assert_eq!(arg["field_default_value"].to_string(), default);
    assert_eq!(arg["stored_in_db"], JsonValue::from(stored));
    assert_eq!(arg["source"], JsonValue::from(source));
    assert_eq!(arg["premium_field"], JsonValue::from(premium));
}

#[tokio::test]
async fn oneshot_alerting_settings_reads_the_row_when_the_file_does_not_own_the_parent() {
    let harness = harness_with_store_row("{}", r#"{"alerting": ["webhook"]}"#);
    harness
        .rows
        .set_row(json!({"alerting": "slack", "alerting_args": {"report_check_interval": 60}}));
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    let slack = find(&listed, "field_name", "slack_alerting");
    assert_eq!(slack["field_value"], json!(false));
    assert_eq!(slack["source"], json!("db"));
    assert_eq!(slack["stored_in_db"], json!(true));

    let report = find(&listed, "field_name", "report_check_interval");
    assert_eq!(report["field_value"], json!(300));
    assert_eq!(report["stored_in_db"], json!(true));
    assert_eq!(report["field_default_value"], json!(300));
    assert_eq!(report["source"], json!("db"));

    let budget = find(&listed, "field_name", "budget_alert_ttl");
    assert_eq!(budget["field_value"], json!(86400));
    assert_eq!(budget["stored_in_db"], json!(false));
    assert_eq!(budget["source"], json!("default"));
}

#[tokio::test]
async fn oneshot_alerting_settings_prefers_the_file_when_alerting_args_is_not_a_mapping() {
    let harness = harness(r#"{"alerting": "slack", "alerting_args": null}"#);
    harness
        .rows
        .set_row(json!({"alerting": ["slack"], "alerting_args": {"report_check_interval": 60}}));
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    let slack = find(&listed, "field_name", "slack_alerting");
    assert_eq!(slack["field_value"], json!(false));
    assert_eq!(slack["source"], json!("config"));
    assert_eq!(slack["stored_in_db"], json!(true));

    let report = find(&listed, "field_name", "report_check_interval");
    assert_eq!(report["field_value"], json!(300));
    assert_eq!(report["stored_in_db"], json!(true));
    assert_eq!(report["source"], json!("default"));
}

#[tokio::test]
async fn oneshot_alerting_settings_answers_a_non_mapping_alerting_args() {
    let harness = harness("{}");
    harness
        .rows
        .set_row(json!({"alerting": {"slack": true}, "alerting_args": ["not", "a", "mapping"]}));
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    let slack = find(&listed, "field_name", "slack_alerting");
    assert_eq!(slack["field_value"], json!(false));
    assert_eq!(slack["source"], json!("unset"));
    assert_eq!(slack["stored_in_db"], json!(true));

    let report = find(&listed, "field_name", "report_check_interval");
    assert_eq!(report["stored_in_db"], json!(false));
    assert_eq!(report["source"], json!("default"));
}

#[tokio::test]
async fn oneshot_alerting_settings_answers_a_null_row() {
    let harness = harness("{}");
    harness.rows.set_row(JsonValue::Null);
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    assert_eq!(listed.len(), 15_usize);
    let slack = find(&listed, "field_name", "slack_alerting");
    assert_eq!(slack["field_value"], json!(false));
    assert_eq!(slack["source"], json!("unset"));
    assert_eq!(slack["stored_in_db"], json!(false));

    let report = find(&listed, "field_name", "report_check_interval");
    assert_eq!(report["source"], json!("default"));
    assert_eq!(report["stored_in_db"], json!(false));
}

#[tokio::test]
async fn oneshot_alerting_settings_answers_a_read_failure_with_the_internal_error() {
    let harness = harness("{}");
    harness.rows.fail_read();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL_BODY);
}

#[tokio::test]
async fn oneshot_alerting_settings_answers_an_unavailable_database_with_a_no_db_connection() {
    let harness = harness("{}");
    harness.rows.fail_unavailable();
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let response = parsed(&body);
    assert_eq!(response["error"]["type"], json!("no_db_connection"));
    assert_eq!(response["error"]["param"], json!("None"));
    assert_eq!(response["error"]["code"], json!("503"));
}

#[tokio::test]
async fn oneshot_alerting_settings_answers_a_non_object_row_with_the_internal_error() {
    let harness = harness("{}");
    harness.rows.set_row(json!(["not", "an", "object"]));
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, INTERNAL_BODY);
}

// dict.get("alerting") is None for a stored null too, so the row does not store the flag
#[tokio::test]
async fn oneshot_alerting_settings_reads_a_null_alerting_as_not_stored() {
    let harness = harness("{}");
    harness.rows.set_row(json!({"alerting": null}));
    let (status, body) = send(&harness, Some(master()), "/alerting/settings").await;
    assert_eq!(status, StatusCode::OK);
    let listed = entries(&body);
    let slack = find(&listed, "field_name", "slack_alerting");
    assert_eq!(slack["field_value"], json!(false));
    assert_eq!(slack["stored_in_db"], json!(false));
    assert_eq!(slack["source"], json!("unset"));
}

// the port hands the route the running proxy's arguments, not the compiled defaults
#[tokio::test]
async fn alerting_args_source_reads_the_live_arguments() {
    let built = proxy_logging().expect("the test logging builds");
    let args: RawAlertingArgs = serde_json::from_value(json!({"report_check_interval": 60}))
        .expect("the raw alerting args");
    values::update_values(
        &built.logging,
        ProxyLoggingUpdate {
            alerting: None,
            alerting_threshold: Some(5.0_f64),
            alert_types: None,
            alerting_args: Some(args),
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        },
    )
    .expect("the update applies");
    assert_eq!(
        built.logging.current_alerting_args().report_check_interval,
        60_u32
    );
}
