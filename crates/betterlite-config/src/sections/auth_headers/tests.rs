#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_headers::{AuthSwitch, PassThroughAuth, PassThroughEndpoint, Settings};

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
    assert!(loaded("litellm_settings: {}\n").metrics_required);
    let explicit = "litellm_settings:\n  require_auth_for_metrics_endpoint: false\n";
    assert!(!loaded(explicit).metrics_required);
    // LiteLLM reads `is not False`, so a string that spells false keeps the endpoint protected
    let quoted = "litellm_settings:\n  require_auth_for_metrics_endpoint: \"false\"\n";
    assert!(loaded(quoted).metrics_required);
    let nulled = "litellm_settings:\n  require_auth_for_metrics_endpoint: null\n";
    assert!(loaded(nulled).metrics_required);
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
    assert!(!loaded(consumed).metrics_required);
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
    let env_source =
        "general_settings:\n  litellm_key_header_name: os.environ/LITELLM_KEY_HEADER_NAME\n";
    assert_eq!(
        settings(env_source, &[("LITELLM_KEY_HEADER_NAME", "x-litellm-key")])
            .unwrap()
            .custom_key_header_name,
        Some("x-litellm-key".to_owned())
    );
    let error = settings(env_source, &[]).unwrap_err();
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

// the credential document carries these endpoints, so the three auth states keep their wire shape: true, false, and absent
#[test]
fn auth_state_serializes_for_the_credential_document() {
    let enforced = PassThroughEndpoint {
        path: None,
        auth: PassThroughAuth::Enforced,
        headers: None,
        custom_auth_parser: None,
    };
    assert_eq!(
        serde_json::to_string(&enforced).unwrap(),
        r#"{"auth":true}"#
    );
    let disabled = PassThroughEndpoint {
        path: None,
        auth: PassThroughAuth::Disabled,
        headers: None,
        custom_auth_parser: None,
    };
    assert_eq!(
        serde_json::to_string(&disabled).unwrap(),
        r#"{"auth":false}"#
    );
    let absent = PassThroughEndpoint {
        path: None,
        auth: PassThroughAuth::Missing,
        headers: None,
        custom_auth_parser: None,
    };
    assert_eq!(serde_json::to_string(&absent).unwrap(), "{}");
}

#[test]
fn no_auth_mode_flags() {
    let enabled = loaded(
        "general_settings:\n  enable_jwt_auth: true\n  enable_oauth2_auth: true\n  enable_oauth2_proxy_auth: false\n",
    );
    assert_eq!(enabled.enable_jwt_auth, AuthSwitch(true));
    assert_eq!(enabled.enable_oauth2_auth, AuthSwitch(true));
    assert_eq!(enabled.enable_oauth2_proxy_auth, AuthSwitch(false));
    let defaults = loaded("general_settings: {}\n");
    assert_eq!(defaults.enable_jwt_auth, AuthSwitch(false));
    assert_eq!(defaults.enable_oauth2_auth, AuthSwitch(false));
    assert_eq!(defaults.enable_oauth2_proxy_auth, AuthSwitch(false));
    // `is True`: a string, a number or a null never enables the switch
    let quoted = loaded(
        "general_settings:\n  enable_jwt_auth: \"true\"\n  enable_oauth2_auth: null\n  enable_oauth2_proxy_auth: false\n",
    );
    assert_eq!(quoted.enable_jwt_auth, AuthSwitch(false));
    assert_eq!(quoted.enable_oauth2_auth, AuthSwitch(false));
    assert_eq!(quoted.enable_oauth2_proxy_auth, AuthSwitch(false));
    let numeric = loaded("general_settings:\n  enable_jwt_auth: 1\n");
    assert_eq!(numeric.enable_jwt_auth, AuthSwitch(false));
}
