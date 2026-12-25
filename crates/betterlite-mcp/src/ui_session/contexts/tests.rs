#![cfg(test)]
use crate::tool_access::tests::support::{admitted, auth};
use crate::ui_session::contexts::is_keyless_mcp_subject;
use crate::ui_session::tests::session;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use rstest::rstest;
use std::future::ready;

#[rstest]
#[case::key(r#"{"user_id":"human"}"#, false)]
#[case::session(r#"{"user_id":"human","team_id":"litellm-dashboard"}"#, true)]
#[tokio::test]
async fn credential_context(#[case] input: &str, #[case] keyless: bool) {
    let dashboard = session();
    let caller = auth(input);
    assert_eq!(is_keyless_mcp_subject(&caller), keyless);
    assert_eq!(
        source_identity(&dashboard.acting_user_auth(&caller).await).team_id,
        source_identity(&caller).team_id
    );
    assert!(is_keyless_mcp_subject(&admitted(false).await));
}
#[tokio::test]
async fn session_uses_admitted_user() {
    let dashboard = session();
    dashboard.access.reads.0.lock().unwrap().human = Some(admitted(false).await);
    let caller = auth(r#"{"user_id":"human","team_id":"litellm-dashboard"}"#);
    assert!(is_keyless_mcp_subject(
        &dashboard.acting_user_auth(&caller).await
    ));
    assert_eq!(
        source_identity(&dashboard.acting_user_auth(&caller).await).team_id,
        None
    );
}
#[tokio::test]
async fn admin_session_keeps_operator() {
    let dashboard = session();
    dashboard.access.reads.0.lock().unwrap().human = Some(admitted(false).await);
    let caller =
        auth(r#"{"user_id":"human","team_id":"litellm-dashboard","user_role":"proxy_admin"}"#);
    assert_eq!(
        source_identity(&dashboard.acting_user_auth(&caller).await).team_id,
        Some("litellm-dashboard")
    );
}
use crate::ui_session::{ContextServers, SessionReadError, UiSessionError};
struct Lister;
impl ContextServers for Lister {
    fn allowed_servers(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, UiSessionError>> + Send {
        ready(match source_identity(auth).team_id {
            Some("fault") => Err(UiSessionError::Read(SessionReadError::Failed(
                "fault".to_owned(),
            ))),
            Some(team) => Ok(vec![team.to_owned()]),
            None => Ok(Vec::new()),
        })
    }
}
#[tokio::test]
async fn context_walk_stops_and_propagates() {
    let dashboard = session();
    {
        let mut state = dashboard.teams.0.lock().unwrap();
        state.database = true;
        state.roster = vec!["server".to_owned(), "fault".to_owned()];
    };
    let caller = auth(r#"{"user_id":"human","team_id":"litellm-dashboard"}"#);
    assert!(
        dashboard
            .can_access_mcp_server(&caller, "server", &Lister)
            .await
            .unwrap()
    );
    let error = dashboard
        .can_access_mcp_server(&caller, "other", &Lister)
        .await
        .unwrap_err();
    assert!(
        matches!(error, UiSessionError::Read(SessionReadError::Failed(message)) if message == "fault")
    );
    assert!(
        !dashboard
            .can_access_mcp_server(&auth("{}"), "server", &Lister)
            .await
            .unwrap()
    );
}
