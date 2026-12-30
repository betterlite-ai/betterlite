#![cfg(test)]

use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use futures_util::FutureExt as _;
use futures_util::future::join;
use tempfile::{TempDir, tempdir};
use tokio::fs;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::sleep;

use super::{FileEdit, LOCK_WAIT, edit_config_file};

const BEFORE: &str = "litellm_settings: {drop_params: true}\n";
const AFTER: &str = "litellm_settings: {drop_params: false}\n";

async fn written_config() -> (TempDir, PathBuf) {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, BEFORE).await.unwrap();
    (folder, path)
}

pub(crate) struct Holder {
    release: oneshot::Sender<()>,
    tasks: JoinSet<()>,
}

impl Holder {
    pub(crate) async fn release(mut self) {
        self.release.send(()).unwrap();
        self.tasks.join_next().await.unwrap().unwrap();
    }
}

pub(crate) async fn held(path: &Path) -> Holder {
    let target = path.to_path_buf();
    let mut tasks = JoinSet::new();
    let (acquired, ready) = oneshot::channel();
    let (release, signal) = oneshot::channel();
    tasks.spawn_blocking(move || {
        let file = File::open(target).unwrap();
        file.try_lock().unwrap();
        acquired.send(()).unwrap();
        let _result = signal.blocking_recv();
        drop(file);
    });
    ready.await.unwrap();
    Holder { release, tasks }
}

#[tokio::test]
async fn a_save_dropped_while_it_waits_never_writes_the_file() {
    let (_folder, path) = written_config().await;
    let holder = held(&path).await;
    let mut saving = Box::pin(edit_config_file::<ConfigStateError, (), _>(
        path.clone(),
        LOCK_WAIT,
        |_path| {
            Ok(FileEdit {
                yaml: Some(AFTER.to_owned()),
                outcome: (),
            })
        },
    ));
    assert!(saving.as_mut().now_or_never().is_none());
    sleep(Duration::from_millis(100)).await;
    assert!(saving.as_mut().now_or_never().is_none());
    drop(saving);
    holder.release().await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(fs::read_to_string(&path).await.unwrap(), BEFORE);
}

#[tokio::test]
async fn a_lock_held_past_the_wait_fails_the_save_as_timed_out() {
    let (_folder, path) = written_config().await;
    let holder = held(&path).await;
    let refused = edit_config_file::<ConfigStateError, (), _>(
        path.clone(),
        Duration::from_millis(100),
        |_path| {
            Ok(FileEdit {
                yaml: Some(AFTER.to_owned()),
                outcome: (),
            })
        },
    )
    .await
    .unwrap_err();
    let ConfigStateError::WriteConfigFile { source, .. } = refused else {
        panic!("expected the write failure");
    };
    assert_eq!(source.kind(), ErrorKind::TimedOut);
    holder.release().await;
    assert_eq!(fs::read_to_string(&path).await.unwrap(), BEFORE);
}

#[tokio::test]
async fn a_released_lock_lets_the_edit_write_and_report_its_outcome() {
    let (_folder, path) = written_config().await;
    let holder = held(&path).await;
    let saving = edit_config_file::<ConfigStateError, u8, _>(path.clone(), LOCK_WAIT, |_path| {
        Ok(FileEdit {
            yaml: Some(AFTER.to_owned()),
            outcome: 7_u8,
        })
    });
    let release = async {
        sleep(Duration::from_millis(100)).await;
        holder.release().await;
    };
    let (outcome, ()) = join(saving, release).await;
    assert_eq!(outcome.unwrap(), 7_u8);
    assert_eq!(fs::read_to_string(&path).await.unwrap(), AFTER);
}

#[tokio::test]
async fn an_edit_without_text_leaves_the_file_as_it_was() {
    let (_folder, path) = written_config().await;
    let outcome = edit_config_file::<ConfigStateError, bool, _>(path.clone(), LOCK_WAIT, |_path| {
        Ok(FileEdit {
            yaml: None,
            outcome: false,
        })
    })
    .await
    .unwrap();
    assert!(!outcome);
    assert_eq!(fs::read_to_string(&path).await.unwrap(), BEFORE);
}
