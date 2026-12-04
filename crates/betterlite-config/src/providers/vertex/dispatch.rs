use secrecy::{ExposeSecret as _, SecretString};

use crate::loader::EnvironmentLookup;
use crate::sections::Sections;
use crate::vertex::VertexDispatchSettings;

#[cfg(test)]
mod vertex_dispatch_settings;

// main.py's two completion entries read these module globals and variables before any handler runs
pub(crate) fn settings(
    sections: &Sections,
    lookup: &dyn EnvironmentLookup,
) -> VertexDispatchSettings {
    let sdk = &sections.resource_sdk_settings;
    VertexDispatchSettings {
        project: non_empty(sdk.vertex_project.clone())
            .or_else(|| non_empty(sdk.vertexai_project.clone())),
        // the dispatch entries never read VERTEX_LOCATION, unlike VertexBase's own location getter
        location: non_empty(sdk.vertex_location.clone())
            .or_else(|| non_empty(sdk.vertexai_location.clone())),
        credentials: sections
            .vertex_credential_sources
            .credentials
            .clone()
            .map(Box::new),
        generic_api_base: non_empty(sdk.api_base.clone()),
        vertex_api_base: non_empty(lookup.lookup("VERTEXAI_API_BASE")),
        gemini_api_base: non_empty(lookup.lookup("GEMINI_API_BASE")),
        generic_api_key: sdk
            .api_key
            .clone()
            .filter(|key| !key.expose_secret().is_empty()),
        environment_key: sections.studio_identity.environment_key.clone(),
        palm_api_key: non_empty(lookup.lookup("PALM_API_KEY")).map(SecretString::from),
    }
}

// an empty environment variable reads as unset everywhere LiteLLM reads one
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}
