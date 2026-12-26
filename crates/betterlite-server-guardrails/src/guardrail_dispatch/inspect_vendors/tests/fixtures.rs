mod cisco;
mod panw;
mod purview;
mod straiker;

pub(super) use self::cisco::serve as serve_cisco;
pub(super) use self::panw::serve as serve_panw;
pub(in crate::guardrail_dispatch) use self::purview::serve as serve_purview;
pub(super) use self::straiker::serve as serve_straiker;

use std::io;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use tokio::task::JoinSet;

pub(super) struct Seen {
    pub(super) path: String,
    pub(super) authorization: Option<String>,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

impl Seen {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        let value = self.headers.get(name)?;
        value.to_str().ok()
    }
}

pub(in crate::guardrail_dispatch) struct Fixture {
    pub(in crate::guardrail_dispatch) base: String,
    pub(super) seen: Arc<Mutex<Vec<Seen>>>,
    pub(super) _server: JoinSet<io::Result<()>>,
}

impl Fixture {
    pub(in crate::guardrail_dispatch) fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(super) fn recorded(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|entry| Seen {
                path: entry.path.clone(),
                authorization: entry.authorization.clone(),
                headers: entry.headers.clone(),
                body: entry.body.clone(),
            })
            .collect()
    }
}

pub(super) fn record(seen: &Arc<Mutex<Vec<Seen>>>, uri: &Uri, headers: &HeaderMap, body: &Bytes) {
    seen.lock().unwrap().push(Seen {
        path: uri.path().to_owned(),
        authorization: headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        headers: headers.clone(),
        body: String::from_utf8(body.to_vec()).unwrap(),
    });
}

pub(super) fn reply(status: u16, body: &str, etag: bool) -> Response {
    let code = StatusCode::from_u16(status).unwrap();
    if etag {
        (
            code,
            [("content-type", "application/json"), ("etag", "\"etag-1\"")],
            body.to_owned(),
        )
            .into_response()
    } else {
        (
            code,
            [("content-type", "application/json")],
            body.to_owned(),
        )
            .into_response()
    }
}
