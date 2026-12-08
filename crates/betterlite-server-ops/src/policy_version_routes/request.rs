use std::collections::BTreeMap;

use betterlite_policy::records::version::{
    PolicyVersionCreateRequest,
    // ast-grep-ignore: no-long-names
    PolicyVersionStatusUpdateRequest as StatusUpdate,
};
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::error::Category;

const FIELD_REQUIRED: &str = "Field required";
const STRING_MESSAGE: &str = "Input should be a valid string";
const JSON_MESSAGE: &str = "JSON decode error";

// One entry of FastAPI's 422 body under "detail"
#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: Vec<&'static str>,
    pub msg: &'static str,
}

#[derive(Debug)]
pub struct PolicyVersionRequestError {
    pub issue: Issue,
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(default)]
    source_policy_id: Option<String>,
}

#[derive(Deserialize)]
struct StatusBody {
    version_status: String,
}

pub fn decode_version_create(
    bytes: &[u8],
) -> Result<PolicyVersionCreateRequest, PolicyVersionRequestError> {
    let body: CreateBody = decode_body(bytes, "source_policy_id")?;
    Ok(PolicyVersionCreateRequest {
        source_policy_id: body.source_policy_id,
    })
}

pub fn decode_version_status(bytes: &[u8]) -> Result<StatusUpdate, PolicyVersionRequestError> {
    let body: StatusBody = decode_body(bytes, "version_status")?;
    Ok(StatusUpdate {
        version_status: body.version_status,
    })
}

pub(super) fn decode_compare_query(
    query: &BTreeMap<String, String>,
) -> Result<(String, String), PolicyVersionRequestError> {
    let Some(version_a) = query.get("version_a") else {
        return Err(missing("version_a"));
    };
    let Some(version_b) = query.get("version_b") else {
        return Err(missing("version_b"));
    };
    Ok((version_a.clone(), version_b.clone()))
}

fn missing(name: &'static str) -> PolicyVersionRequestError {
    PolicyVersionRequestError {
        issue: Issue {
            kind: "missing",
            loc: vec!["query", name],
            msg: FIELD_REQUIRED,
        },
    }
}

fn decode_body<Body>(bytes: &[u8], field: &'static str) -> Result<Body, PolicyVersionRequestError>
where
    Body: DeserializeOwned,
{
    match serde_json::from_slice::<Body>(bytes) {
        Ok(body) => Ok(body),
        Err(error) => Err(PolicyVersionRequestError {
            issue: decode_issue(&error, field),
        }),
    }
}

fn decode_issue(error: &serde_json::Error, field: &'static str) -> Issue {
    match error.classify() {
        Category::Data => Issue {
            kind: "string_type",
            loc: vec!["body", field],
            msg: STRING_MESSAGE,
        },
        Category::Io | Category::Syntax | Category::Eof => Issue {
            kind: "json_invalid",
            loc: vec!["body"],
            msg: JSON_MESSAGE,
        },
    }
}
