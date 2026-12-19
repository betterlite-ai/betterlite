#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{self, Future};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{Empty, Sink, empty};

use crate::errors::HarnessError;
use crate::sandbox::local::LocalSandbox;
use crate::sandbox::local::process::PROCESS_KILL_GRACE;
use crate::sandbox::{CompletedRun, Process, Sandbox, SandboxCommand};

struct FakeProcess {
    stdout: Empty,
    stderr: Empty,
}

impl Process for FakeProcess {
    type Stdin = Sink;
    type Stdout = Empty;
    type Stderr = Empty;

    fn stdin(&mut self) -> Option<&mut Sink> {
        None
    }

    fn close_stdin(&mut self) {}

    fn stdout(&mut self) -> &mut Empty {
        &mut self.stdout
    }

    fn stderr(&mut self) -> &mut Empty {
        &mut self.stderr
    }

    fn wait(&mut self) -> impl Future<Output = Result<i32, HarnessError>> + Send {
        future::ready(Ok(7_i32))
    }

    fn kill(&mut self) -> impl Future<Output = Result<(), HarnessError>> + Send {
        future::ready(Ok(()))
    }
}

struct RecordingSandbox {
    calls: Mutex<BTreeSet<&'static str>>,
    is_container: bool,
}

impl RecordingSandbox {
    fn record(&self, name: &'static str) {
        self.calls.lock().unwrap().insert(name);
    }
}

impl Sandbox for RecordingSandbox {
    type Process = FakeProcess;

    fn workdir(&self) -> &'static str {
        self.record("workdir");
        "/fake/workdir"
    }

    fn is_container(&self) -> bool {
        self.record("is_container");
        self.is_container
    }

    fn exec(
        &self,
        _command: &SandboxCommand,
    ) -> impl Future<Output = Result<FakeProcess, HarnessError>> + Send {
        self.record("exec");
        future::ready(Ok(FakeProcess {
            stdout: empty(),
            stderr: empty(),
        }))
    }

    fn run(
        &self,
        _command: &SandboxCommand,
        _timeout: Duration,
        _max_output_bytes: usize,
    ) -> impl Future<Output = Result<CompletedRun, HarnessError>> + Send {
        self.record("run");
        future::ready(Ok(CompletedRun {
            stdout: "fake stdout".to_owned(),
            stderr: "fake stderr".to_owned(),
            exit_code: 9_i32,
        }))
    }

    fn read(
        &self,
        _path: &str,
        _max_bytes: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HarnessError>> + Send {
        self.record("read");
        future::ready(Ok(b"fake bytes".to_vec()))
    }

    fn write(
        &self,
        _path: &str,
        _data: &[u8],
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.record("write");
        future::ready(Ok(()))
    }

    fn host_url(&self, port: u16) -> String {
        self.record("host_url");
        format!("http://fake.invalid:{port}")
    }

    fn which(
        &self,
        _binary: &str,
    ) -> impl Future<Output = Result<Option<String>, HarnessError>> + Send {
        self.record("which");
        future::ready(Ok(Some("/fake/bin/tool".to_owned())))
    }

    fn snapshot(
        &self,
    ) -> impl Future<Output = Result<BTreeMap<String, String>, HarnessError>> + Send {
        self.record("snapshot");
        future::ready(Ok(BTreeMap::from([(
            "file.txt".to_owned(),
            "hash".to_owned(),
        )])))
    }

    fn tempdir(&self) -> impl Future<Output = Result<String, HarnessError>> + Send {
        self.record("tempdir");
        future::ready(Ok("/fake/tmp".to_owned()))
    }

    fn close(&self) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.record("close");
        future::ready(Ok(()))
    }
}

#[tokio::test]
async fn forwards_every_method() {
    let sandbox = Arc::new(RecordingSandbox {
        calls: Mutex::new(BTreeSet::new()),
        is_container: true,
    });
    let command = SandboxCommand {
        argv: vec!["true".to_owned()],
        env: BTreeMap::new(),
        cwd: None,
    };
    assert_eq!(sandbox.workdir(), "/fake/workdir");
    assert!(sandbox.is_container());
    forwards_process(&sandbox, &command).await;
    forwards_files(&sandbox).await;
    assert_eq!(
        *sandbox.calls.lock().unwrap(),
        BTreeSet::from([
            "workdir",
            "is_container",
            "exec",
            "run",
            "read",
            "write",
            "host_url",
            "which",
            "snapshot",
            "tempdir",
            "close",
        ])
    );
}

#[test]
fn forwards_false_container_flag() {
    let sandbox = Arc::new(RecordingSandbox {
        calls: Mutex::new(BTreeSet::new()),
        is_container: false,
    });
    assert!(!sandbox.is_container());
}

async fn forwards_process(sandbox: &Arc<RecordingSandbox>, command: &SandboxCommand) {
    let mut process = sandbox.exec(command).await.unwrap();
    assert_eq!(process.wait().await.unwrap(), 7_i32);
    let completed = sandbox
        .run(command, Duration::from_millis(10), 1024)
        .await
        .unwrap();
    assert_eq!(completed.exit_code, 9_i32);
    assert_eq!(completed.stdout, "fake stdout");
    assert_eq!(completed.stderr, "fake stderr");
}

async fn forwards_files(sandbox: &Arc<RecordingSandbox>) {
    assert_eq!(
        sandbox.read("/fake/file", 1024).await.unwrap(),
        b"fake bytes".to_vec()
    );
    sandbox.write("/fake/out", b"data").await.unwrap();
    assert_eq!(sandbox.host_url(4321), "http://fake.invalid:4321");
    assert_eq!(
        sandbox.which("claude").await.unwrap(),
        Some("/fake/bin/tool".to_owned())
    );
    assert_eq!(
        sandbox.snapshot().await.unwrap(),
        BTreeMap::from([("file.txt".to_owned(), "hash".to_owned())])
    );
    assert_eq!(sandbox.tempdir().await.unwrap(), "/fake/tmp");
    sandbox.close().await.unwrap();
}

#[tokio::test]
async fn clones_share_state() {
    let root = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(
        LocalSandbox::new(
            root.path(),
            &BTreeMap::new(),
            root.path().to_path_buf(),
            PROCESS_KILL_GRACE,
        )
        .unwrap(),
    );
    let clone = Arc::clone(&sandbox);
    let path = format!("{}/shared.txt", clone.workdir());
    clone.write(&path, b"shared state").await.unwrap();
    let read = sandbox.read(&path, 1024).await.unwrap();
    assert_eq!(read, b"shared state".to_vec());
}
