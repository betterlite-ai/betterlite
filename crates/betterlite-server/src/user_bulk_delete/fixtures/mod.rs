pub mod log;
pub mod memory;
pub mod recording;

use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate};

use self::log::EffectLog;
use self::memory::{FailurePoint, MemoryDatabase, MemorySeed};
use self::recording::{RecordingInvalidation, RecordingJwt, RecordingKeyAudit, RecordingUserAudit};
use crate::user_bulk_delete::service::UserBulkDelete;

// the gauge a case leaves unset, so the metric step runs with nothing to write
#[derive(Clone, Copy, Default)]
pub struct NullGauge;

impl Collector for NullGauge {
    fn labels(&self, _labels: &[(&str, &str)]) -> Self {
        Self
    }

    fn update(&self, _update: MetricUpdate) {}
}

// every double one batch runs against, wired to the effect log they all write
pub struct BatchFixture {
    pub effects: EffectLog,
    pub database: MemoryDatabase,
    pub jwt: RecordingJwt,
    pub invalidation: RecordingInvalidation,
    pub key_audit: RecordingKeyAudit,
    pub user_audit: RecordingUserAudit,
    pub settings: PrometheusLabelSettings,
}

pub fn fixture(
    seed: MemorySeed,
    failures: BTreeSet<FailurePoint>,
    fail_user: Option<String>,
) -> BatchFixture {
    let effects = EffectLog::default();
    let jwt = RecordingJwt {
        effects: effects.clone(),
        mappings: seed.jwt_mappings.clone(),
    };
    let database = MemoryDatabase {
        seed,
        failures: failures.clone(),
        effects: effects.clone(),
    };
    let invalidation = RecordingInvalidation {
        effects: effects.clone(),
        failures: failures.clone(),
    };
    let key_audit = RecordingKeyAudit {
        effects: effects.clone(),
        failures,
    };
    let user_audit = RecordingUserAudit {
        effects: effects.clone(),
        fail_user,
        in_flight: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    };
    BatchFixture {
        effects,
        database,
        jwt,
        invalidation,
        key_audit,
        user_audit,
        settings: PrometheusLabelSettings::with_defaults(),
    }
}

impl BatchFixture {
    #[must_use]
    pub fn service(&self) -> UserBulkDelete<'_, NullGauge> {
        UserBulkDelete {
            session: &self.database,
            jwt: &self.jwt,
            key_audit: &self.key_audit,
            user_audit: &self.user_audit,
            invalidation: &self.invalidation,
            gauge: None,
            labels: LabelSource::Values {
                settings: &self.settings,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
        }
    }
}
