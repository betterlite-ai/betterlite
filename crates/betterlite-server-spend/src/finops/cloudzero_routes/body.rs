use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_path_to_error::Segment;

#[derive(Debug, Serialize)]
pub(crate) struct ValidationIssue {
    #[serde(rename = "type")]
    pub(crate) issue_type: &'static str,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct ValidationBody {
    pub(crate) detail: Vec<ValidationIssue>,
}

// FastAPI's 422 for a body its pydantic model refuses, down to a loc that names the field.
pub(crate) fn decode_body<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Vec<ValidationIssue>> {
    serde_path_to_error::deserialize(&mut serde_json::Deserializer::from_slice(bytes))
        .map_err(|error| vec![issue(&error)])
}

fn issue(error: &serde_path_to_error::Error<serde_json::Error>) -> ValidationIssue {
    let mut loc = vec![String::from("body")];
    for segment in error.path().iter() {
        loc.push(match segment {
            Segment::Map { key } => key.clone(),
            Segment::Seq { index } => index.to_string(),
            Segment::Enum { variant } => variant.clone(),
            Segment::Unknown => String::from("?"),
        });
    }
    ValidationIssue {
        issue_type: "value_error",
        loc,
        msg: error.inner().to_string(),
    }
}
