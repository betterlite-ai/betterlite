use betterlite_db::spend_flush::monitor::SpendMonitorSettings;
use betterlite_db::spend_partitions::calendar::PartitionInterval;
use betterlite_db::spend_retention::batches::settings::{CleanupGeneralSettings, CleanupSettings};
use rust_decimal::Decimal;

use super::queue::DEFAULT_QUEUE_MAX_BYTES;
use super::retention::DEFAULT_BOUNDS;
use super::{
    DEFAULT_DEQUEUE_COUNT, DEFAULT_MAX_PROMPT_LENGTH, DEFAULT_PRECREATE_AHEAD, Settings,
    SpendUpdates,
};

impl Default for Settings {
    fn default() -> Self {
        Self {
            store_prompts_in_spend_logs: false,
            max_string_length_prompt_in_db: DEFAULT_MAX_PROMPT_LENGTH,
            missing_session_id: None,
            spend_updates: SpendUpdates::Allowed,
            disable_spend_logs: Some(false),
            max_budget: Decimal::ZERO,
            disable_end_user_cost_tracking: None,
            enable_prometheus_only: None,
            use_redis_transaction_buffer: false,
            max_redis_buffer_dequeue_count: DEFAULT_DEQUEUE_COUNT,
            partition_interval: PartitionInterval::Day,
            precreate_ahead: DEFAULT_PRECREATE_AHEAD,
            spend_log_queue_max_bytes: DEFAULT_QUEUE_MAX_BYTES,
            spend_logs_url: None,
            spend_log_monitor: SpendMonitorSettings::DEFAULT,
            retention: CleanupSettings {
                general: CleanupGeneralSettings::default(),
                defaults: DEFAULT_BOUNDS,
            },
            cold_storage_custom_logger: None,
        }
    }
}
