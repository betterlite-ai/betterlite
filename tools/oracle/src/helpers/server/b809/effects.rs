use std::sync::{Mutex, MutexGuard};

use betterlite_server_management::team_member_resets::fixtures::harness::Harness;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;

// The member spend write, the budget link, the rows read and the published counter.
#[derive(Debug, Default, Serialize)]
pub(super) struct Effects {
    spend_writes: Vec<Option<f64>>,
    budget_writes: Vec<Option<String>>,
    budget_reads: Vec<String>,
    member_reads: Vec<bool>,
    counter: Option<f64>,
}

impl Effects {
    pub(super) fn of(harness: &Harness) -> Self {
        let spend_writes = lock(&harness.db.spend_writes)
            .clone()
            .into_iter()
            .map(|amount| amount.to_f64())
            .collect();
        let published = *lock(&harness.invalidation.counter);
        Self {
            spend_writes,
            budget_writes: lock(&harness.db.budget_writes).clone(),
            budget_reads: lock(&harness.db.budget_reads).clone(),
            member_reads: lock(&harness.db.member_reads).clone(),
            counter: published.and_then(|amount| amount.to_f64()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
