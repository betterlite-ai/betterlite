#![cfg(test)]

use std::env::current_exe;
use std::process::Command;

mod auth_pubsub;
mod capture_rate;
mod deployment_support;
mod object_reloads;
mod ptu_rollup;
mod spend_reports;
mod support;
mod sync_steps;
mod tuning_baseline;

#[test]
fn monthly_reports_follow_the_host_timezone() {
    let output = Command::new(current_exe().unwrap())
        .arg("--exact")
        .arg("background_jobs::adapters::tests::spend_reports::monthly_delay_rolls_over_december_into_january")
        .env("TZ", "JST-9")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}
