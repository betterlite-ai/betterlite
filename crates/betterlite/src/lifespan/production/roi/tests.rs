#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_server::app::admin::roi::RoiSlot;

use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{ProxyScheduler, SystemClock};
use crate::scheduled_job_stagger::NextRunTime;

use super::{ROI_REFRESH_JOB_ID, refresh, register_roi_refresh};

fn scheduler() -> ProxyScheduler {
    let defaults = JobDefaults::from_env(&BTreeMap::new()).unwrap();
    ProxyScheduler::new(defaults, Arc::new(SystemClock))
}

#[test]
fn the_refresh_job_runs_every_thirty_seconds_from_now() {
    let mut held = scheduler();
    let Ok(()) = register_roi_refresh(&mut held, Arc::new(RoiSlot::new())) else {
        panic!("the ROI refresh job should register");
    };
    let Some(job) = held.get_job(ROI_REFRESH_JOB_ID) else {
        panic!("the scheduler should hold roi_calculator_refresh");
    };
    assert_eq!(job.id, "roi_calculator_refresh");
    assert_eq!(job.period_seconds, Some(30));
    assert_eq!(job.next_run_time, NextRunTime::Unset);
    assert!(job.scheduled_for.is_some());
}

#[test]
fn a_second_registration_replaces_the_job() {
    let mut held = scheduler();
    let slot = Arc::new(RoiSlot::new());
    let Ok(()) = register_roi_refresh(&mut held, Arc::clone(&slot)) else {
        panic!("the first registration should succeed");
    };
    let Ok(()) = register_roi_refresh(&mut held, slot) else {
        panic!("replace_existing should let the second registration through");
    };
    assert!(held.get_job(ROI_REFRESH_JOB_ID).is_some());
}

#[tokio::test]
async fn a_run_before_mount_roi_does_nothing() {
    let slot = RoiSlot::new();
    refresh(&slot).await;
    assert!(slot.get().is_none());
}
