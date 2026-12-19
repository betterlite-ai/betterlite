#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::ConfigLoader;

#[test]
fn unset_variables_are_absent() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    assert_eq!(config.sections.sso_presence, Settings::default());
}

#[rstest]
#[case::empty(["", "", "", "", ""])]
#[case::configured(["ms", "google", "generic", "https://idp.example/metadata", "<idp/>"])]
fn keeps_each_sso_value(#[case] values: [&str; 5]) {
    let [microsoft, google, generic, url, xml] = values;
    let lookup = BTreeMap::from([
        ("MICROSOFT_CLIENT_ID".to_owned(), microsoft.to_owned()),
        ("GOOGLE_CLIENT_ID".to_owned(), google.to_owned()),
        ("GENERIC_CLIENT_ID".to_owned(), generic.to_owned()),
        ("SAML_IDP_METADATA_URL".to_owned(), url.to_owned()),
        ("SAML_IDP_METADATA_XML".to_owned(), xml.to_owned()),
    ]);
    let settings = ConfigLoader { lookup }
        .load("{}")
        .unwrap()
        .sections
        .sso_presence;
    assert_eq!(settings.microsoft_client_id.as_deref(), Some(microsoft));
    assert_eq!(settings.google_client_id.as_deref(), Some(google));
    assert_eq!(settings.generic_client_id.as_deref(), Some(generic));
    assert_eq!(settings.saml_idp_metadata_url.as_deref(), Some(url));
    assert_eq!(settings.saml_idp_metadata_xml.as_deref(), Some(xml));
}
