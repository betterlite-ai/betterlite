use super::super::access::check_model_access;
use super::fakes::{
    Entities, Harness, keyed, membership_row, model_context, project_row, string_list, team_row,
    text, token, user_row,
};

const MODEL: &str = "gpt-4o";
const DENIED: &str = "The requested model 'gpt-4o' is not available for this API key, or the model name is invalid. Check the models available to you and try again.";
const CREDENTIALS: &str = "Model access denied: sampling requires a valid LiteLLM API key or admin credential. OAuth-only sessions cannot trigger proxy model calls without explicit authorization.";

fn team_entities(team_id: &str, models: &[&str]) -> Option<Entities> {
    Some(Entities {
        team: Some(Ok(team_row(team_id, models))),
        user: None,
        project: None,
    })
}

#[tokio::test]
async fn credential_gate_denies_placeholder_session() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = token(&[("user_id", text("user-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, CREDENTIALS);
}

#[tokio::test]
async fn admin_role_passes_the_credential_gate_without_an_api_key() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = token(&[("user_role", text("proxy_admin"))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn key_grant_denies_a_model_outside_its_list() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("models", string_list(&["other"]))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn team_grant_denies_a_model_outside_its_list() {
    let harness = {
        let mut built = Harness::default();
        built.entities = team_entities("team-1", &["other"]);
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("team-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn user_grant_is_skipped_when_the_key_carries_a_team() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Ok(team_row("team-1", &["gpt-4o"]))),
            user: Some(Ok(user_row("user-1", &["other"]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn team_member_scope_denies_a_model_outside_the_member_allowlist() {
    let mut harness = {
        let mut built = Harness::default();
        built.entities = team_entities("team-1", &["gpt-4o"]);
        built
    };
    harness.admission.memberships.row = Some(membership_row("user-1", "team-1", &["other"]));
    let models = model_context(&harness);
    let admission = harness.admission.team_admission(&models);
    let wiring = harness.wiring(&models, Some(&admission));
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn team_member_read_failure_carries_its_own_text() {
    let mut harness = {
        let mut built = Harness::default();
        built.entities = team_entities("team-1", &["gpt-4o"]);
        built
    };
    harness.admission.memberships.failing = true;
    let models = model_context(&harness);
    let admission = harness.admission.team_admission(&models);
    let wiring = harness.wiring(&models, Some(&admission));
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(
        denial.message,
        "Model access denied: the API key is not authorized to use model 'gpt-4o'. No db connected"
    );
}

#[tokio::test]
async fn user_grant_denies_a_model_outside_its_list() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: Some(Ok(user_row("user-1", &["other"]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn project_grant_denies_a_model_outside_its_list() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: None,
            project: Some(Ok(project_row("proj-1", &["other"]))),
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("project_id", text("proj-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn project_grant_runs_after_the_team_grant_passes() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Ok(team_row("team-1", &["gpt-4o"]))),
            user: None,
            project: Some(Ok(project_row("proj-1", &["other"]))),
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("team-1")), ("project_id", text("proj-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn team_read_failure_skips_the_team_and_its_member_scope() {
    let mut harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Err(())),
            user: None,
            project: None,
        });
        built
    };
    harness.admission.memberships.row = Some(membership_row("user-1", "team-1", &["other"]));
    let models = model_context(&harness);
    let admission = harness.admission.team_admission(&models);
    let wiring = harness.wiring(&models, Some(&admission));
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn user_read_failure_skips_the_user_grant() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: Some(Err(())),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn project_read_failure_skips_the_project_grant() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: None,
            project: Some(Err(())),
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("project_id", text("proj-1"))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn empty_team_id_takes_the_user_grant() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: Some(Ok(user_row("user-1", &["other"]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("")), ("user_id", text("user-1"))]);
    let denial = check_model_access(MODEL, &wiring, &caller).await.unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, DENIED);
}

#[tokio::test]
async fn empty_user_id_takes_no_user_grant() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: Some(Ok(user_row("user-1", &["other"]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text(""))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn empty_project_id_is_not_checked() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: None,
            project: Some(Ok(project_row("proj-1", &["other"]))),
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("project_id", text(""))]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}

#[tokio::test]
async fn entities_absent_skips_every_entity_grant() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[
        ("team_id", text("team-1")),
        ("user_id", text("user-1")),
        ("project_id", text("proj-1")),
    ]);
    assert!(check_model_access(MODEL, &wiring, &caller).await.is_none());
}
