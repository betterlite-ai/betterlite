use crate::api::request_destination::RequestData;
use crate::api::request_intake::input::IntakePrincipal;
use crate::api::request_metadata_safety::metadata::MetadataField;

// the caller address the forwarded-for choice reads; the edge lifts these two fields off the HTTP request
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientAddress {
    pub forwarded_for: Option<String>,
    pub client_host: Option<String>,
}

// one preparation run: the intake result the tail completes, the caller's decoded body it restores from,
// and the authenticated principal and metadata slot the tail re-reads
#[derive(Debug, Clone)]
pub struct RequestSetupInput {
    pub data: RequestData,
    pub source: RequestData,
    pub principal: IntakePrincipal,
    pub metadata_variable_name: MetadataField,
    pub client: ClientAddress,
}

#[derive(Debug, Clone)]
pub struct RequestSetupResult {
    pub data: RequestData,
    pub excluded_policies: Vec<String>,
}
