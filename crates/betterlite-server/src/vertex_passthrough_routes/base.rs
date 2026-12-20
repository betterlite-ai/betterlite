use crate::vertex_passthrough_auth::base_url::{VertexLocationError, passthrough_vertex_base_url};

// the two BaseVertexAIPassThroughHandler classes, which differ only in the host they hand back
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VertexBaseKind {
    Discovery,
    AiPlatform,
}

pub(crate) const DISCOVERY_BASE_TARGET_URL: &str = "https://discoveryengine.googleapis.com/";

// _VERTEX_LOCATION_REQUIRED_DETAIL, written on one line as LiteLLM writes it
pub(crate) const LOCATION_REQUIRED_DETAIL: &str = "No Vertex AI location for this request. Include /projects/<project>/locations/<location>/ in the \
     route, set vertex_location in default_vertex_config (or DEFAULT_VERTEXAI_LOCATION), or add the \
     model to model_list with use_in_pass_through: true.";

#[derive(Debug, thiserror::Error)]
pub(crate) enum BaseTargetError {
    #[error("vertex_location is required")]
    LocationRequired,
    #[error("invalid vertex_location format")]
    InvalidLocation,
}

// get_default_base_target_url: discovery ignores the location, aiplatform needs one and validates it
pub(crate) fn base_target_url(
    kind: VertexBaseKind,
    location: Option<&str>,
) -> Result<String, BaseTargetError> {
    match kind {
        VertexBaseKind::Discovery => Ok(DISCOVERY_BASE_TARGET_URL.to_owned()),
        VertexBaseKind::AiPlatform => match passthrough_vertex_base_url(location) {
            Ok(base) => Ok(base),
            Err(VertexLocationError::Required) => Err(BaseTargetError::LocationRequired),
            Err(VertexLocationError::InvalidFormat) => Err(BaseTargetError::InvalidLocation),
        },
    }
}
