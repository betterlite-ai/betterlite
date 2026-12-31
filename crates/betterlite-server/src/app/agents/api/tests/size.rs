use std::sync::Arc;

use betterlite_config::sections::includes::{ConfigMap, MAX_CONFIG_BYTES};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    PublicGroupConfigWriter as _, PublicGroupStore as _,
};
use tempfile::tempdir;
use tokio::fs;

use super::{MASTER, config, names, point_config, state_for, write_error, writer_over};
use crate::app::agents::api::group_writer::{GroupWriteError, checked_yaml};
use crate::app::agents::api::public_groups::PublicAgentGroups;

// serde_saphyr writes a long string as a block scalar, so measure the overhead at the limit's length.
fn padded(extra: usize) -> ConfigMap {
    let limit = usize::try_from(MAX_CONFIG_BYTES).unwrap();
    let mut values = ConfigMap::new();
    values.insert("padding".to_owned(), JsonValue::String("x".repeat(limit)));
    let written = serde_saphyr::to_string(&values).unwrap().len();
    let fill = limit
        .checked_sub(written.checked_sub(limit).unwrap())
        .and_then(|room| room.checked_add(extra))
        .unwrap();
    values.insert("padding".to_owned(), JsonValue::String("x".repeat(fill)));
    values
}

#[test]
fn a_config_at_the_size_limit_is_written_and_one_byte_more_is_not() {
    let written = checked_yaml(&padded(0)).unwrap();
    assert_eq!(u64::try_from(written.len()).unwrap(), MAX_CONFIG_BYTES);
    let refused = checked_yaml(&padded(1)).unwrap_err();
    let over = MAX_CONFIG_BYTES.checked_add(1);
    assert!(matches!(refused, GroupWriteError::TooLarge { size } if Some(size) == over));
}

#[tokio::test]
async fn a_save_over_the_size_limit_keeps_the_file() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let mut source = b"environment_variables:\n  PADDING: ".to_vec();
    source.resize(usize::try_from(MAX_CONFIG_BYTES).unwrap(), b'x');
    fs::write(&path, &source).await.unwrap();
    let state = state_for(&config(MASTER, &[]));
    point_config(&state, path.clone(), false).await;
    let running = PublicAgentGroups::default();
    let failure = writer_over(&state)
        .save_public_groups(names(&["agent-1"]), Arc::new(running.clone()))
        .await
        .unwrap_err();
    assert!(matches!(
        write_error(&failure),
        GroupWriteError::TooLarge { .. }
    ));
    assert_eq!(running.groups(), Some(names(&["agent-1"])));
    assert_eq!(fs::read(&path).await.unwrap(), source);
}
