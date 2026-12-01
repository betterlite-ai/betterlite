use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;
use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;
use serde_json::Number;

// SlackAlertingArgs.model_fields in class order, kept to LiteLLM's allowed table: log_to_console is not exposed there
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AlertingArg {
    DailyReportFrequency,
    ReportCheckInterval,
    BudgetAlertTtl,
    OutageAlertTtl,
    RegionOutageAlertTtl,
    MinorOutageAlertThreshold,
    MajorOutageAlertThreshold,
    MaxOutageAlertListSize,
    DailySpendPerUserThreshold,
    MonthlySpendPerUserThreshold,
    SpendAnomalyMultiplier,
    SpendAnomalyBaselineDays,
    SpendAnomalyMinSpend,
    UserSpendCheckInterval,
}

// one allowed_args row: the arg it exposes, its UI type and LiteLLM's description, in table order
pub(super) struct ArgSpec {
    pub arg: AlertingArg,
    pub name: &'static str,
    pub field_type: &'static str,
    pub description: &'static str,
}

pub(super) const ALLOWED_ARGS: [ArgSpec; 14] = [
    ArgSpec {
        arg: AlertingArg::DailyReportFrequency,
        name: "daily_report_frequency",
        field_type: "Integer",
        description: "Frequency of receiving deployment latency/failure reports. Default is 12hours. Value is in seconds.",
    },
    ArgSpec {
        arg: AlertingArg::ReportCheckInterval,
        name: "report_check_interval",
        field_type: "Integer",
        description: "Frequency of checking cache if report should be sent. Background process. Default is once per hour. Value is in seconds.",
    },
    ArgSpec {
        arg: AlertingArg::BudgetAlertTtl,
        name: "budget_alert_ttl",
        field_type: "Integer",
        description: "Cache ttl for budgets alerts. Prevents spamming same alert, each time budget is crossed. Value is in seconds.",
    },
    ArgSpec {
        arg: AlertingArg::OutageAlertTtl,
        name: "outage_alert_ttl",
        field_type: "Integer",
        description: "Cache ttl for model outage alerts. Sets time-window for errors. Default is 1 minute. Value is in seconds.",
    },
    ArgSpec {
        arg: AlertingArg::RegionOutageAlertTtl,
        name: "region_outage_alert_ttl",
        field_type: "Integer",
        description: "Cache ttl for provider-region based outage alerts. Alert sent if 2+ models in same region report errors. Sets time-window for errors. Default is 1 minute. Value is in seconds.",
    },
    ArgSpec {
        arg: AlertingArg::MinorOutageAlertThreshold,
        name: "minor_outage_alert_threshold",
        field_type: "Integer",
        description: "The number of errors that count as a model/region minor outage. ('400' error code is not counted).",
    },
    ArgSpec {
        arg: AlertingArg::MajorOutageAlertThreshold,
        name: "major_outage_alert_threshold",
        field_type: "Integer",
        description: "The number of errors that countas a model/region major outage. ('400' error code is not counted).",
    },
    ArgSpec {
        arg: AlertingArg::MaxOutageAlertListSize,
        name: "max_outage_alert_list_size",
        field_type: "Integer",
        description: "Maximum number of errors to store in cache. For a given model/region. Prevents memory leaks.",
    },
    ArgSpec {
        arg: AlertingArg::DailySpendPerUserThreshold,
        name: "daily_spend_per_user_threshold",
        field_type: "Float",
        description: "Alert when a user's spend for the current day (UTC) crosses this USD amount. Off by default.",
    },
    ArgSpec {
        arg: AlertingArg::MonthlySpendPerUserThreshold,
        name: "monthly_spend_per_user_threshold",
        field_type: "Float",
        description: "Alert when a user's spend for the current calendar month (UTC) crosses this USD amount. Off by default.",
    },
    ArgSpec {
        arg: AlertingArg::SpendAnomalyMultiplier,
        name: "spend_anomaly_multiplier",
        field_type: "Float",
        description: "Flag a user's spend as anomalous when today's spend exceeds this multiple of their trailing daily average.",
    },
    ArgSpec {
        arg: AlertingArg::SpendAnomalyBaselineDays,
        name: "spend_anomaly_baseline_days",
        field_type: "Integer",
        description: "Number of trailing days used to compute a user's daily average spend for anomaly detection.",
    },
    ArgSpec {
        arg: AlertingArg::SpendAnomalyMinSpend,
        name: "spend_anomaly_min_spend",
        field_type: "Float",
        description: "Minimum spend (USD) a user must reach today before an anomaly alert can fire. Reduces false positives.",
    },
    ArgSpec {
        arg: AlertingArg::UserSpendCheckInterval,
        name: "user_spend_check_interval",
        field_type: "Integer",
        description: "How often (in seconds) to check per-user spend thresholds and anomalies. Default is hourly.",
    },
];

impl AlertingArg {
    // the live alerting_args.model_dump() value; a money field renders as Python's float
    pub(super) fn value(self, args: &SlackAlertingArgs) -> JsonValue {
        match self {
            Self::DailyReportFrequency => JsonValue::from(args.daily_report_frequency),
            Self::ReportCheckInterval => JsonValue::from(args.report_check_interval),
            Self::BudgetAlertTtl => JsonValue::from(args.budget_alert_ttl),
            Self::OutageAlertTtl => JsonValue::from(args.outage_alert_ttl),
            Self::RegionOutageAlertTtl => JsonValue::from(args.region_outage_alert_ttl),
            Self::MinorOutageAlertThreshold => JsonValue::from(args.minor_outage_alert_threshold),
            Self::MajorOutageAlertThreshold => JsonValue::from(args.major_outage_alert_threshold),
            Self::MaxOutageAlertListSize => JsonValue::from(args.max_outage_alert_list_size),
            Self::DailySpendPerUserThreshold => money(args.daily_user_spend_threshold),
            Self::MonthlySpendPerUserThreshold => money(args.monthly_user_spend_threshold),
            Self::SpendAnomalyMultiplier => money(Some(args.spend_anomaly_multiplier)),
            Self::SpendAnomalyBaselineDays => JsonValue::from(args.spend_anomaly_baseline_days),
            Self::SpendAnomalyMinSpend => money(Some(args.spend_anomaly_min_spend)),
            Self::UserSpendCheckInterval => JsonValue::from(args.user_spend_check_interval),
        }
    }
}

fn money(amount: Option<Decimal>) -> JsonValue {
    amount
        .as_ref()
        .map(Decimal::as_f64)
        .and_then(Number::from_f64)
        .map_or(JsonValue::Null, JsonValue::Number)
}
