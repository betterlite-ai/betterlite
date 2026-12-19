use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(skip)]
    _unused: (),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub microsoft_client_id: Option<String>,
    pub google_client_id: Option<String>,
    pub generic_client_id: Option<String>,
    pub saml_idp_metadata_url: Option<String>,
    pub saml_idp_metadata_xml: Option<String>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Discovery distinguishes an empty OAuth client ID from an absent one.
        Ok(Settings {
            microsoft_client_id: lookup.lookup("MICROSOFT_CLIENT_ID"),
            google_client_id: lookup.lookup("GOOGLE_CLIENT_ID"),
            generic_client_id: lookup.lookup("GENERIC_CLIENT_ID"),
            saml_idp_metadata_url: lookup.lookup("SAML_IDP_METADATA_URL"),
            saml_idp_metadata_xml: lookup.lookup("SAML_IDP_METADATA_XML"),
        })
    }
}
