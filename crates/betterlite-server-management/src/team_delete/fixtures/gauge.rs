use std::sync::{Arc, Mutex};

use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate, MetricValue};

use super::world::lock;

#[derive(Clone, Default)]
pub struct JournalGauge {
    pub journal: Arc<Mutex<Vec<String>>>,
    pub labels: Vec<(String, String)>,
}

impl Collector for JournalGauge {
    fn labels(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            journal: Arc::clone(&self.journal),
            labels: labels
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn update(&self, update: MetricUpdate) {
        let MetricUpdate::Set(MetricValue::Finite(value)) = update else {
            return;
        };
        let mut journal = lock(&self.journal);
        let rendered = self
            .labels
            .iter()
            .map(|(name, label_value)| format!("{name}={label_value}"))
            .collect::<Vec<String>>()
            .join(",");
        journal.push(format!("metric:{rendered}:{value}"));
        drop(journal);
    }
}
