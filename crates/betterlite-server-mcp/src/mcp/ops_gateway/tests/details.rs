use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use rstest::rstest;
use secrecy::SecretString;
use url::Url;

use super::call::authenticated_context;
use super::fake::{self, Call, Credential, Fake, Forwarded, Script};
use crate::mcp::ops_gateway::dispatch::GatewayOperations;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::GatewayOperation;
use crate::mcp::ops_gateway::results::GatewayResult;

#[rstest]
#[case::list_prompts(GatewayOperation::ListPrompts)]
#[case::list_resources(GatewayOperation::ListResources)]
#[case::list_resource_templates(GatewayOperation::ListResourceTemplates)]
#[case::get_prompt(GatewayOperation::GetPrompt(GetPromptRequestParams::default()))]
#[case::read_resource(GatewayOperation::ReadResource(Url::parse("https://example.test/resource").unwrap()))]
#[tokio::test]
async fn prompt_and_resource_operations_reject_proxy_mode_with_method_not_found(
    #[case] operation: GatewayOperation,
) {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_proxy_mode = true;
    let error = operations.execute(operation, &context).await.unwrap_err();
    let GatewayError::Mcp { code, message } = error else {
        panic!("expected a proxy rejection")
    };
    // literals, so a mutated constant cannot satisfy both sides of the assertion
    assert_eq!(code, -32601);
    assert_eq!(message, "Operation unavailable on /mcp/proxy");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn list_prompts_returns_the_discovered_prompts() {
    let script = Script {
        prompts: vec![fake::prompt("greet")],
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::ListPrompts, &fake::context())
        .await
        .unwrap();
    let GatewayResult::ListPrompts(listing) = result else {
        panic!("expected a prompt listing")
    };
    assert_eq!(listing.prompts, vec![fake::prompt("greet")]);
    assert_eq!(listing.next_cursor, None);
    assert_eq!(listing.meta, None);
    assert_eq!(
        fake.calls(),
        vec![Call::Discover {
            kind: "prompts",
            names: None,
            proxy_mode: false,
            forwarded: Forwarded::default(),
        }]
    );
}

#[tokio::test]
async fn list_prompts_forwards_the_request_credentials_to_the_discovery() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = authenticated_context("srv", WireCompat::Legacy);
    context.mcp_servers = Some(vec!["srv".to_owned()]);
    operations
        .execute(GatewayOperation::ListPrompts, &context)
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::Discover {
        kind,
        names,
        proxy_mode,
        forwarded,
    } = &calls[0]
    else {
        panic!("expected the discovery listing")
    };
    assert_eq!(*kind, "prompts");
    assert_eq!(names, &Some(vec!["srv".to_owned()]));
    assert!(!*proxy_mode);
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![
                Credential::Auth,
                Credential::Token,
                Credential::ServerHeaders,
                Credential::Oauth,
            ],
            raw_headers: 1,
            client_ip: Some("10.0.0.7".to_owned()),
        }
    );
}

#[tokio::test]
async fn list_resources_returns_the_discovered_resources() {
    let script = Script {
        resources: vec![fake::resource("file:///one")],
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::ListResources, &fake::context())
        .await
        .unwrap();
    let GatewayResult::ListResources(listing) = result else {
        panic!("expected a resource listing")
    };
    assert_eq!(listing.resources, vec![fake::resource("file:///one")]);
    assert_eq!(listing.next_cursor, None);
    assert_eq!(listing.meta, None);
}

#[tokio::test]
async fn list_resource_templates_returns_the_discovered_templates() {
    let script = Script {
        templates: vec![fake::template("file:///{name}")],
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::ListResourceTemplates, &fake::context())
        .await
        .unwrap();
    let GatewayResult::ListResourceTemplates(listing) = result else {
        panic!("expected a template listing")
    };
    assert_eq!(
        listing.resource_templates,
        vec![fake::template("file:///{name}")]
    );
    assert_eq!(listing.next_cursor, None);
    assert_eq!(listing.meta, None);
}

#[tokio::test]
async fn get_prompt_requires_an_allowed_server() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let params = GetPromptRequestParams {
        name: "srv-greet".to_owned(),
        arguments: None,
    };
    let error = operations
        .execute(GatewayOperation::GetPrompt(params), &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Http { status, detail } = error else {
        panic!("expected an HTTP rejection")
    };
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        JsonValue::String("User not allowed to get this prompt.".to_owned())
    );
    assert_eq!(
        fake.calls(),
        vec![Call::RequestScope {
            names: None,
            client_ip: None,
            forwarded: Forwarded::default(),
        }]
    );
}

#[rstest]
#[case::bare_name("greet")]
#[case::unknown_prefix("other-greet")]
#[tokio::test]
async fn get_prompt_rejects_a_name_whose_prefix_names_no_allowed_server(#[case] name: &str) {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let params = GetPromptRequestParams {
        name: name.to_owned(),
        arguments: None,
    };
    let error = operations
        .execute(GatewayOperation::GetPrompt(params), &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Http { status, detail } = error else {
        panic!("expected an HTTP rejection")
    };
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        JsonValue::String("User not allowed to get this prompt.".to_owned())
    );
}

fn expected_prompt_calls() -> Vec<Call> {
    vec![
        Call::RequestScope {
            names: Some(vec!["srv".to_owned()]),
            client_ip: Some("10.0.0.9".to_owned()),
            forwarded: Forwarded {
                client_ip: Some("10.0.0.9".to_owned()),
                ..Forwarded::default()
            },
        },
        Call::GetPrompt {
            server: "srv".to_owned(),
            prompt: "a-b".to_owned(),
            arguments: Some(vec!["x".to_owned()]),
            header_auth: true,
            forwarded: Forwarded {
                client_ip: Some("10.0.0.9".to_owned()),
                ..Forwarded::default()
            },
        },
    ]
}

#[tokio::test]
async fn get_prompt_splits_at_the_first_separator_and_reads_the_bare_name() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        get_prompt: Ok(
            serde_json::from_str(r#"{"description":"the prompt","messages":[]}"#).unwrap(),
        ),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_auth_header = Some(SecretString::from("token"));
    context.mcp_servers = Some(vec!["srv".to_owned()]);
    context.client_ip = Some("10.0.0.9".to_owned());
    let params = GetPromptRequestParams {
        name: "srv-a-b".to_owned(),
        arguments: Some(BTreeMap::from([("x".to_owned(), "1".to_owned())])),
    };
    let result = operations
        .execute(GatewayOperation::GetPrompt(params), &context)
        .await
        .unwrap();
    let GatewayResult::GetPrompt(prompt) = result else {
        panic!("expected a prompt")
    };
    assert_eq!(prompt.description.as_deref(), Some("the prompt"));
    assert_eq!(fake.calls(), expected_prompt_calls());
}

#[tokio::test]
async fn get_prompt_forwards_the_request_credentials_to_the_scope() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    context.client_ip = Some("10.0.0.9".to_owned());
    let params = GetPromptRequestParams {
        name: "srv-greet".to_owned(),
        arguments: None,
    };
    operations
        .execute(GatewayOperation::GetPrompt(params), &context)
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::RequestScope { forwarded, .. } = &calls[0] else {
        panic!("expected the scope request")
    };
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![Credential::Auth],
            client_ip: Some("10.0.0.9".to_owned()),
            ..Forwarded::default()
        }
    );
}

#[tokio::test]
async fn get_prompt_forwards_the_request_credentials_to_the_detail_call() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    context.client_ip = Some("10.0.0.9".to_owned());
    let params = GetPromptRequestParams {
        name: "srv-greet".to_owned(),
        arguments: None,
    };
    operations
        .execute(GatewayOperation::GetPrompt(params), &context)
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::GetPrompt { forwarded, .. } = &calls[1] else {
        panic!("expected the prompt read")
    };
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![Credential::Auth],
            raw_headers: 1,
            client_ip: Some("10.0.0.9".to_owned()),
        }
    );
}

#[tokio::test]
async fn get_prompt_uses_the_configured_prefix_separator() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = GatewayOperations::new(
        fake.clone(),
        Vec::new(),
        PrefixPolicy {
            separator: ":".to_owned(),
            short_prefix_enabled: false,
        },
    );
    let params = GetPromptRequestParams {
        name: "srv:greet".to_owned(),
        arguments: None,
    };
    operations
        .execute(GatewayOperation::GetPrompt(params), &fake::context())
        .await
        .unwrap();
    assert_eq!(
        fake.calls()[1],
        Call::GetPrompt {
            server: "srv".to_owned(),
            prompt: "greet".to_owned(),
            arguments: None,
            header_auth: false,
            forwarded: Forwarded::default(),
        }
    );
}

#[tokio::test]
async fn get_prompt_passes_a_backend_failure_on() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        get_prompt: Err(GatewayError::Http {
            status: 404,
            detail: JsonValue::String("no such prompt".to_owned()),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let params = GetPromptRequestParams {
        name: "srv-greet".to_owned(),
        arguments: None,
    };
    let error = operations
        .execute(GatewayOperation::GetPrompt(params), &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Http { status, detail } = error else {
        panic!("expected an HTTP error")
    };
    assert_eq!(status, 404);
    assert_eq!(detail, JsonValue::String("no such prompt".to_owned()));
}

#[tokio::test]
async fn get_prompt_maps_a_header_preparation_failure_to_an_auth_error() {
    let mut broken = fake::server("srv");
    broken.fields.auth_type = Some(MCPAuth::Oauth2);
    broken.fields.upstream_token_header = Some("bad header".to_owned());
    let script = Script {
        request_scope: Ok(vec![broken]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let params = GetPromptRequestParams {
        name: "srv-greet".to_owned(),
        arguments: None,
    };
    let error = operations
        .execute(GatewayOperation::GetPrompt(params), &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Other {
        error_type,
        message,
    } = error
    else {
        panic!("expected an auth error")
    };
    assert_eq!(error_type, "AuthError");
    assert!(message.contains("bad header"));
    assert_eq!(
        fake.calls(),
        vec![Call::RequestScope {
            names: None,
            client_ip: None,
            forwarded: Forwarded::default(),
        }]
    );
}

#[tokio::test]
async fn read_resource_requires_an_allowed_server() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let url = Url::parse("https://example.test/resource").unwrap();
    let error = operations
        .execute(GatewayOperation::ReadResource(url), &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Http { status, detail } = error else {
        panic!("expected an HTTP rejection")
    };
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        JsonValue::String("User not allowed to read this resource.".to_owned())
    );
}

#[tokio::test]
async fn read_resource_rejects_more_than_one_allowed_server() {
    let script = Script {
        request_scope: Ok(vec![fake::server("one"), fake::server("two")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let url = Url::parse("https://example.test/resource").unwrap();
    let error = operations
        .execute(GatewayOperation::ReadResource(url), &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Http { status, detail } = error else {
        panic!("expected an HTTP rejection")
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        JsonValue::String(
            "Multiple MCP servers configured; read_resource currently supports exactly one allowed server."
                .to_owned()
        )
    );
}

#[tokio::test]
async fn read_resource_reads_from_the_only_allowed_server() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        read_resource: Ok(serde_json::from_str(
            r#"{"contents":[{"uri":"https://example.test/resource","text":"body"}]}"#,
        )
        .unwrap()),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_auth_header = Some(SecretString::from("token"));
    let url = Url::parse("https://example.test/resource").unwrap();
    let result = operations
        .execute(GatewayOperation::ReadResource(url), &context)
        .await
        .unwrap();
    let GatewayResult::ReadResource(resource) = result else {
        panic!("expected a resource")
    };
    assert_eq!(resource.contents.len(), 1);
    assert_eq!(resource.contents[0].text.as_deref(), Some("body"));
    assert_eq!(
        fake.calls(),
        vec![
            Call::RequestScope {
                names: None,
                client_ip: None,
                forwarded: Forwarded::default(),
            },
            Call::ReadResource {
                server: "srv".to_owned(),
                url: "https://example.test/resource".to_owned(),
                header_auth: true,
                forwarded: Forwarded::default(),
            },
        ]
    );
}

#[tokio::test]
async fn read_resource_forwards_the_request_credentials_to_the_scope() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    context.client_ip = Some("10.0.0.9".to_owned());
    let url = Url::parse("https://example.test/resource").unwrap();
    operations
        .execute(GatewayOperation::ReadResource(url), &context)
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::RequestScope { forwarded, .. } = &calls[0] else {
        panic!("expected the scope request")
    };
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![Credential::Auth],
            client_ip: Some("10.0.0.9".to_owned()),
            ..Forwarded::default()
        }
    );
}

#[tokio::test]
async fn read_resource_forwards_the_request_credentials_to_the_detail_call() {
    let script = Script {
        request_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    context.client_ip = Some("10.0.0.9".to_owned());
    let url = Url::parse("https://example.test/resource").unwrap();
    operations
        .execute(GatewayOperation::ReadResource(url), &context)
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::ReadResource { forwarded, .. } = &calls[1] else {
        panic!("expected the resource read")
    };
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![Credential::Auth],
            raw_headers: 1,
            client_ip: Some("10.0.0.9".to_owned()),
        }
    );
}
