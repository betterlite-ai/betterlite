use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use tempfile::TempDir;

const VAULT_BODY: &str = "{\"data\":{\"data\":{\"key\":\"sk-vault-secret\"}}}";

const CUSTOM_LOGGER: &str = "
class CustomLogger:
    async def async_log_audit_log_event(self, audit_log):
        pass
";

const RECORDER_MODULE: &str = r#"
from betterlite.integrations.custom_logger import CustomLogger

class Recorder(CustomLogger):
    async def async_log_audit_log_event(self, audit_log):
        with open(r"__OUTPUT__", "a", encoding="utf-8") as handle:
            handle.write(audit_log["id"] + "\n")

recorder = Recorder()
"#;

pub(crate) fn proxied_client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client builds")
}

pub(crate) struct MockVault {
    pub(crate) address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stopping: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl MockVault {
    pub(crate) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stopping = Arc::new(AtomicBool::new(false));
        let server = {
            let request_log = Arc::clone(&requests);
            let stop_signal = Arc::clone(&stopping);
            thread::Builder::new()
                .name("b10295-mock-vault".to_owned())
                .spawn(move || serve_vault(&listener, &request_log, &stop_signal))
                .unwrap()
        };
        Self {
            address,
            requests,
            stopping,
            server: Some(server),
        }
    }

    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn serve_vault(listener: &TcpListener, requests: &Mutex<Vec<String>>, stopping: &AtomicBool) {
    while !stopping.load(Ordering::Relaxed) {
        let Ok((mut stream, _peer)) = listener.accept() else {
            break;
        };
        answer_vault(&mut stream, requests);
    }
}

fn answer_vault(stream: &mut TcpStream, requests: &Mutex<Vec<String>>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let head = read_vault_request(stream);
    let body = if head.starts_with(b"GET /v1/secret/data/STORE_MODEL_IN_DB ") {
        r#"{"data":{"data":{"key":"True"}}}"#
    } else {
        VAULT_BODY
    };
    requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(String::from_utf8(head).unwrap());
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    drop(stream.write_all(response.as_bytes()));
}

fn read_vault_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut head = Vec::new();
    let mut chunk = [0_u8; 512];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).unwrap_or_default();
        if read == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    head
}

impl Drop for MockVault {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        drop(TcpStream::connect(self.address));
        if let Some(server) = self.server.take() {
            let _joined = server.join();
        }
    }
}

pub(crate) struct Workspace {
    pub(crate) directory: TempDir,
    pub(crate) config_path: PathBuf,
}

impl Workspace {
    pub(crate) fn new() -> Self {
        let directory = tempfile::tempdir().expect("the workspace exists");
        let config_path = directory.path().join("config.yaml");
        fs::write(&config_path, b"model_list: []\n").expect("the config is written");
        let workspace = Self {
            directory,
            config_path,
        };
        workspace.file("betterlite/__init__.py", "");
        workspace.file("betterlite/integrations/__init__.py", "");
        workspace.file("betterlite/integrations/custom_logger.py", CUSTOM_LOGGER);
        workspace
    }

    pub(crate) fn file(&self, relative: &str, source: &str) {
        let path = self.directory.path().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("the package directory is created");
        }
        fs::write(path, source).expect("the fixture module is written");
    }

    pub(crate) fn module(&self, name: &str, source: &str) -> String {
        self.file(&format!("{name}.py"), source);
        name.to_owned()
    }

    pub(crate) fn recorder(&self) -> String {
        let output = self.directory.path().join("delivered.txt");
        let path = output.to_str().expect("the fixture path is UTF-8");
        let source = RECORDER_MODULE.replace("__OUTPUT__", path);
        self.module("b10295_recorder", &source)
    }
}
