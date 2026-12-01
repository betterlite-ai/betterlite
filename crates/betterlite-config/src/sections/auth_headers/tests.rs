#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_headers::{PassThroughAuth, Settings};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.auth_headers)
}

fn loaded(source: &str) -> Settings {
    settings(source, &[]).unwrap()
}

#[test]
fn metrics_default_true_and_explicit_false() {
    assert!(loaded("litellm_settings: {}\n").require_auth_for_metrics_endpoint);
    let source = "litellm_settings:\n  require_auth_for_metrics_endpoint: false\n";
    assert!(!loaded(source).require_auth_for_metrics_endpoint);
    // LiteLLM reads `is not False`, so a string that spells false keeps the endpoint protected
    let source = "litellm_settings:\n  require_auth_for_metrics_endpoint: \"false\"\n";
    assert!(loaded(source).require_auth_for_metrics_endpoint);
    let source = "litellm_settings:\n  require_auth_for_metrics_endpoint: null\n";
    assert!(loaded(source).require_auth_for_metrics_endpoint);
}

#[test]
fn general_settings_metrics_is_not_read_here() {
    let source = "general_settings:\n  require_auth_for_metrics_endpoint: false\n";
    let error = settings(source, &[]).unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { .. }), "{error}");
    assert!(
        error
            .to_string()
            .contains("general_settings.require_auth_for_metrics_endpoint"),
        "{error}"
    );
    // the same value under litellm_settings is the one this section reads
    let consumed = "litellm_settings:\n  require_auth_for_metrics_endpoint: false\n";
    assert!(!loaded(consumed).require_auth_for_metrics_endpoint);
}

#[test]
fn custom_header_name_default_none() {
    assert_eq!(
        loaded("general_settings: {}\n").custom_key_header_name,
        None
    );
    let source = "general_settings:\n  litellm_key_header_name: X-Custom-Key\n";
    assert_eq!(
        loaded(source).custom_key_header_name,
        Some("X-Custom-Key".to_owned())
    );
    let source =
        "general_settings:\n  litellm_key_header_name: os.environ/LITELLM_KEY_HEADER_NAME\n";
    assert_eq!(
        settings(source, &[("LITELLM_KEY_HEADER_NAME", "x-litellm-key")])
            .unwrap()
            .custom_key_header_name,
        Some("x-litellm-key".to_owned())
    );
    let error = settings(source, &[]).unwrap_err();
    assert!(
        error.to_string().contains("LITELLM_KEY_HEADER_NAME"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("general_settings.litellm_key_header_name"),
        "{error}"
    );
}

#[test]
fn passthrough_auth_default_true() {
    let source = "\
general_settings:
  pass_through_endpoints:
    - path: /missing
      target: http://upstream
      include_subpath: true
    - path: /enforced
      auth: true
      headers: {litellm_user_api_key: x-user-key}
      custom_auth_parser: langfuse
    - {path: /false, auth: false}
    - {path: /null, auth: null}
    - {path: /text, auth: \"true\"}
";
    let resolved = loaded(source);
    let endpoints = resolved.pass_through_endpoints.unwrap();
    let auths: Vec<PassThroughAuth> = endpoints.iter().map(|endpoint| endpoint.auth).collect();
    assert_eq!(
        auths,
        [
            PassThroughAuth::Enforced,
            PassThroughAuth::Enforced,
            PassThroughAuth::Disabled,
            PassThroughAuth::Disabled,
            PassThroughAuth::Disabled,
        ]
    );
    assert_eq!(endpoints[0].path.as_deref(), Some("/missing"));
    assert_eq!(
        endpoints[1].headers.as_ref().unwrap()["litellm_user_api_key"],
        "x-user-key"
    );
    assert_eq!(endpoints[1].custom_auth_parser.as_deref(), Some("langfuse"));
}

#[test]
fn no_auth_mode_flags() {
    let resolved = loaded(
        "general_settings:\n  enable_jwt_auth: true\n  enable_oauth2_auth: true\n  enable_oauth2_proxy_auth: false\n",
    );
    assert!(resolved.enable_jwt_auth);
    assert!(resolved.enable_oauth2_auth);
    assert!(!resolved.enable_oauth2_proxy_auth);
    let default = loaded("general_settings: {}\n");
    assert!(!default.enable_jwt_auth);
    assert!(!default.enable_oauth2_auth);
    assert!(!default.enable_oauth2_proxy_auth);
    // `is True`: a string, a number or a null never enables the switch
    let resolved = loaded(
        "general_settings:\n  enable_jwt_auth: \"true\"\n  enable_oauth2_auth: null\n  enable_oauth2_proxy_auth: false\n",
    );
    assert!(!resolved.enable_jwt_auth);
    assert!(!resolved.enable_oauth2_auth);
    assert!(!resolved.enable_oauth2_proxy_auth);
    let resolved = loaded("general_settings:\n  enable_jwt_auth: 1\n");
    assert!(!resolved.enable_jwt_auth);
}
