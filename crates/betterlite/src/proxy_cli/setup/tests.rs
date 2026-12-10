#![cfg(test)]

use super::RunError;
use crate::proxy_cli::deps::CliIo;
use std::error::Error as _;
use std::future::pending;
use tokio::task::{JoinError, JoinSet};

#[tokio::test]
async fn task_error_keeps_cause() {
    let mut tasks = JoinSet::new();
    tasks.spawn(pending::<()>());
    tasks.abort_all();
    let source = tasks.join_next().await.unwrap().unwrap_err();
    let detail = source.to_string();
    let error = RunError::from(source);
    assert_eq!(error.exit_code(), 1);
    assert!(
        error
            .source()
            .unwrap()
            .downcast_ref::<JoinError>()
            .unwrap()
            .is_cancelled()
    );
    let (io, stdout, stderr) = CliIo::buffered();
    error.report(&io).unwrap();
    assert!(stdout.text().is_empty());
    assert_eq!(
        stderr.text(),
        format!("Error: setup worker failed: {detail}\n")
    );
}
