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

impl AlertingArg {
    pub(super) const ALL: [Self; 14] = [
        Self::DailyReportFrequency,
        Self::ReportCheckInterval,
        Self::BudgetAlertTtl,
        Self::OutageAlertTtl,
        Self::RegionOutageAlertTtl,
        Self::MinorOutageAlertThreshold,
        Self::MajorOutageAlertThreshold,
        Self::MaxOutageAlertListSize,
        Self::DailySpendPerUserThreshold,
        Self::MonthlySpendPerUserThreshold,
        Self::SpendAnomalyMultiplier,
        Self::SpendAnomalyBaselineDays,
        Self::SpendAnomalyMinSpend,
        Self::UserSpendCheckInterval,
    ];

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::DailyReportFrequency => "daily_report_frequency",
            Self::ReportCheckInterval => "report_check_interval",
            Self::BudgetAlertTtl => "budget_alert_ttl",
            Self::OutageAlertTtl => "outage_alert_ttl",
            Self::RegionOutageAlertTtl => "region_outage_alert_ttl",
            Self::MinorOutageAlertThreshold => "minor_outage_alert_threshold",
            Self::MajorOutageAlertThreshold => "major_outage_alert_threshold",
            Self::MaxOutageAlertListSize => "max_outage_alert_list_size",
            Self::DailySpendPerUserThreshold => "daily_spend_per_user_threshold",
            Self::MonthlySpendPerUserThreshold => "monthly_spend_per_user_threshold",
            Self::SpendAnomalyMultiplier => "spend_anomaly_multiplier",
            Self::SpendAnomalyBaselineDays => "spend_anomaly_baseline_days",
            Self::SpendAnomalyMinSpend => "spend_anomaly_min_spend",
            Self::UserSpendCheckInterval => "user_spend_check_interval",
        }
    }

    pub(super) const fn field_type(self) -> &'static str {
        match self {
            Self::DailySpendPerUserThreshold
            | Self::MonthlySpendPerUserThreshold
            | Self::SpendAnomalyMultiplier
            | Self::SpendAnomalyMinSpend => "Float",
            Self::DailyReportFrequency
            | Self::ReportCheckInterval
            | Self::BudgetAlertTtl
            | Self::OutageAlertTtl
            | Self::RegionOutageAlertTtl
            | Self::MinorOutageAlertThreshold
            | Self::MajorOutageAlertThreshold
            | Self::MaxOutageAlertListSize
            | Self::SpendAnomalyBaselineDays
            | Self::UserSpendCheckInterval => "Integer",
        }
    }

    pub(super) const fn description(self) -> &'static str {
        match self {
            Self::DailyReportFrequency => {
                "Frequency of receiving deployment latency/failure reports. Default is 12hours. Value is in seconds."
            }
            Self::ReportCheckInterval => {
                "Frequency of checking cache if report should be sent. Background process. Default is once per hour. Value is in seconds."
            }
            Self::BudgetAlertTtl => {
                "Cache ttl for budgets alerts. Prevents spamming same alert, each time budget is crossed. Value is in seconds."
            }
            Self::OutageAlertTtl => {
                "Cache ttl for model outage alerts. Sets time-window for errors. Default is 1 minute. Value is in seconds."
            }
            Self::RegionOutageAlertTtl => {
                "Cache ttl for provider-region based outage alerts. Alert sent if 2+ models in same region report errors. Sets time-window for errors. Default is 1 minute. Value is in seconds."
            }
            Self::MinorOutageAlertThreshold => {
                "The number of errors that count as a model/region minor outage. ('400' error code is not counted)."
            }
            Self::MajorOutageAlertThreshold => {
                "The number of errors that countas a model/region major outage. ('400' error code is not counted)."
            }
            Self::MaxOutageAlertListSize => {
                "Maximum number of errors to store in cache. For a given model/region. Prevents memory leaks."
            }
            Self::DailySpendPerUserThreshold => {
                "Alert when a user's spend for the current day (UTC) crosses this USD amount. Off by default."
            }
            Self::MonthlySpendPerUserThreshold => {
                "Alert when a user's spend for the current calendar month (UTC) crosses this USD amount. Off by default."
            }
            Self::SpendAnomalyMultiplier => {
                "Flag a user's spend as anomalous when today's spend exceeds this multiple of their trailing daily average."
            }
            Self::SpendAnomalyBaselineDays => {
                "Number of trailing days used to compute a user's daily average spend for anomaly detection."
            }
            Self::SpendAnomalyMinSpend => {
                "Minimum spend (USD) a user must reach today before an anomaly alert can fire. Reduces false positives."
            }
            Self::UserSpendCheckInterval => {
                "How often (in seconds) to check per-user spend thresholds and anomalies. Default is hourly."
            }
        }
    }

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
