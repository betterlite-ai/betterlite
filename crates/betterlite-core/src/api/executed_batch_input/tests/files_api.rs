use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

use super::support::{block_on, locked};

use super::super::provider::{
    FILES_API_PROBE_TIMEOUT_SECONDS, FilesApiProbe, HttpFilesApiProbe, HttpGetter,
};

#[derive(Debug, thiserror::Error)]
#[error("the scripted getter failed")]
struct GetterFailure;

#[derive(Clone, Copy, Debug)]
enum GetterAnswer {
    Status(u16),
    Fail,
}

struct SeenRequest {
    url: String,
    headers: Option<BTreeMap<String, String>>,
    timeout_seconds: f64,
}

struct ScriptedGetter {
    answer: GetterAnswer,
    seen: Mutex<Vec<SeenRequest>>,
}

#[async_trait]
impl HttpGetter for ScriptedGetter {
    type Error = GetterFailure;

    async fn get(
        &self,
        url: &str,
        headers: Option<&BTreeMap<String, String>>,
        timeout_seconds: f64,
    ) -> Result<u16, GetterFailure> {
        locked(&self.seen).push(SeenRequest {
            url: url.to_owned(),
            headers: headers.cloned(),
            timeout_seconds,
        });
        match self.answer {
            GetterAnswer::Status(status) => Ok(status),
            GetterAnswer::Fail => Err(GetterFailure),
        }
    }
}

#[test]
fn the_files_api_probe_reads_the_files_route() {
    let probe = HttpFilesApiProbe {
        getter: ScriptedGetter {
            answer: GetterAnswer::Status(404),
            seen: Mutex::new(Vec::new()),
        },
    };
    assert!(block_on(
        probe.lacks_files_api("http://vllm.test/v1/", Some("sk-test"))
    ));
    let seen = locked(&probe.getter.seen);
    assert_eq!(seen.len(), 1);
    let request = seen.first().expect("the getter is called once");
    assert_eq!(request.url, "http://vllm.test/v1/files");
    assert_eq!(
        request.headers.as_ref(),
        Some(&BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer sk-test".to_owned(),
        )]))
    );
    assert_eq!(request.timeout_seconds, FILES_API_PROBE_TIMEOUT_SECONDS);
}

#[test]
fn a_served_files_api_is_not_missing() {
    let probe = HttpFilesApiProbe {
        getter: ScriptedGetter {
            answer: GetterAnswer::Status(200),
            seen: Mutex::new(Vec::new()),
        },
    };
    assert!(!block_on(
        probe.lacks_files_api("http://vllm.test/v1", Some("sk-test"))
    ));
}

#[test]
fn a_failed_probe_is_not_missing() {
    let probe = HttpFilesApiProbe {
        getter: ScriptedGetter {
            answer: GetterAnswer::Fail,
            seen: Mutex::new(Vec::new()),
        },
    };
    assert!(!block_on(
        probe.lacks_files_api("http://vllm.test/v1", Some("sk-test"))
    ));
}

#[test]
fn a_probe_without_a_key_sends_no_authorization() {
    let probe = HttpFilesApiProbe {
        getter: ScriptedGetter {
            answer: GetterAnswer::Status(404),
            seen: Mutex::new(Vec::new()),
        },
    };
    assert!(block_on(
        probe.lacks_files_api("http://vllm.test/v1", Some(""))
    ));
    let seen = locked(&probe.getter.seen);
    let request = seen.first().expect("the getter is called once");
    assert_eq!(request.headers, None);
}
