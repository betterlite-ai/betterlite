use betterlite_db::worker_heartbeat::{HostnameError, WorkerIdentity};

use crate::background_jobs::heartbeat::PostgresHeartbeat;
use crate::background_jobs::ports::WorkerHeartbeat as _;

use super::support::{Harness, capture_logs};

struct TestIdentity;

impl WorkerIdentity for TestIdentity {
    fn hostname(&self) -> Result<String, HostnameError> {
        Ok("test-host".to_owned())
    }

    fn generate_worker_id(&self) -> String {
        "test-worker".to_owned()
    }
}

#[tokio::test]
async fn a_failed_heartbeat_session_is_logged_at_debug() {
    let heartbeat =
        PostgresHeartbeat::new(Harness::database(), Some("worker-1"), &TestIdentity).unwrap();
    let (logs, _guard) = capture_logs();
    heartbeat.beat().await;
    assert!(
        logs.contents()
            .contains("Proxy worker heartbeat write failed:")
    );
}

#[tokio::test]
async fn a_failed_heartbeat_deregister_is_logged_at_debug() {
    let heartbeat =
        PostgresHeartbeat::new(Harness::database(), Some("worker-1"), &TestIdentity).unwrap();
    let (logs, _guard) = capture_logs();
    heartbeat.deregister().await;
    assert!(
        logs.contents()
            .contains("Proxy worker heartbeat deregister failed:")
    );
}
