#![cfg(test)]

use std::process::Command;
use std::time::Duration;

use crate::exited_process::exited_within;
use tokio::time::timeout;

#[tokio::test]
async fn a_reaped_child_has_exited() {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(exited_within(pid, Duration::from_secs(5)).await);
}

#[tokio::test]
async fn an_unreaped_child_has_exited() {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    assert!(exited_within(pid, Duration::from_secs(5)).await);
    child.wait().unwrap();
}

#[tokio::test]
async fn a_child_that_exits_while_the_wait_runs_has_exited() {
    let mut child = Command::new("sleep").arg("0.2").spawn().unwrap();
    let pid = child.id();
    assert!(exited_within(pid, Duration::from_secs(5)).await);
    child.wait().unwrap();
}

#[tokio::test]
async fn a_running_child_has_not_exited() {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    // the outer timer keeps a wait that never returns a test failure instead of a hang
    let waited = timeout(
        Duration::from_secs(5),
        exited_within(pid, Duration::from_millis(100)),
    )
    .await;
    assert!(matches!(waited, Ok(false)));
    child.kill().unwrap();
    child.wait().unwrap();
}
