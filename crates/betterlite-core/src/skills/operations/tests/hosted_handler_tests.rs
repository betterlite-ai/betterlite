use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::skills::create::hosted::{HostedCreateSkillRequest, HostedSkillsCreator};
use crate::api::skills::get_delete::handler::SkillsHandlerError;
use crate::api::skills::get_delete::hosted::{HostedSkillRequest, HostedSkillsHandler};
use crate::api::skills::list::hosted::{HostedListSkillsRequest, HostedSkillsLister};
use crate::skills::operations::HostedSkillOps;
use crate::skills::operations::hosted::HostedSkillHandler;
use crate::skills::store::repository::{SkillRepository, SkillWrite};
use crate::skills::store::{HostedSkillStore, SkillPage};

use super::support::{self, Effect, ScriptedRepository, number};

const NO_DATABASE: &str =
    "Prisma client is not initialized. Database connection required for LiteLLM skills.";

struct UnavailableRepository;

impl SkillRepository for UnavailableRepository {
    fn availability(&self) -> Result<(), TableError> {
        Err(TableError::Database(DbError::NoDbConnected))
    }

    fn create(
        &self,
        _write: SkillWrite,
    ) -> impl Future<Output = Result<SkillTable, TableError>> + Send {
        ready(Err(TableError::Database(DbError::NoDbConnected)))
    }

    fn find_unique(
        &self,
        _skill_id: &str,
    ) -> impl Future<Output = Result<Option<SkillTable>, TableError>> + Send {
        ready(Err(TableError::Database(DbError::NoDbConnected)))
    }

    fn find_many(
        &self,
        _page: SkillPage,
        _created_by: Option<Vec<String>>,
    ) -> impl Future<Output = Result<Vec<SkillTable>, TableError>> + Send {
        ready(Err(TableError::Database(DbError::NoDbConnected)))
    }

    fn delete(&self, _skill_id: &str) -> impl Future<Output = Result<(), TableError>> + Send {
        ready(Err(TableError::Database(DbError::NoDbConnected)))
    }
}

fn caller_json(text: &str) -> Json {
    let parsed: Json = serde_json::from_str(text).unwrap();
    assert!(
        matches!(parsed, Json::Object(_)),
        "the caller fixture is an object"
    );
    parsed
}

fn provider_parts(error: SkillsHandlerError) -> (u16, String, bool) {
    let SkillsHandlerError::Provider {
        status_code,
        message,
        status_code_is_synthesized,
        ..
    } = error
    else {
        panic!("the handler must answer a provider error");
    };
    (status_code, message, status_code_is_synthesized)
}

fn created_write(repository: &ScriptedRepository) -> SkillWrite {
    let effects = repository.effects();
    let Effect::Create(write) = effects.first().unwrap() else {
        panic!("create must reach the repository once");
    };
    (**write).clone()
}

fn upload_tuple(name: &str, content: &str, file_type: Option<&str>) -> Json {
    let mut tuple = vec![support::text(name), support::text(content)];
    tuple.push(file_type.map_or(Json::Null, support::text));
    Json::List(tuple)
}

#[test]
fn hosted_handler_create_maps_request_fields_into_the_store() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let mut metadata = IndexMap::new();
        metadata.insert("tier".to_owned(), number(2));
        let files = vec![
            upload_tuple("first.zip", "Zmlyc3Q=", Some("text/plain")),
            upload_tuple("second.zip", "c2Vjb25k", None),
        ];
        let request = HostedCreateSkillRequest {
            display_title: Some("Title"),
            description: Some("Desc"),
            instructions: Some("Do"),
            files: Some(&files),
            metadata: Some(&metadata),
            user_id: Some("bob"),
            user_api_key_auth: Some(&caller),
            litellm_call_id: Some("call-9"),
        };
        let skill = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap();
        assert_eq!(skill.id, support::SKILL_ID);
        assert_eq!(skill.display_title.as_deref(), Some("Title"));
        assert_eq!(skill.description.as_deref(), Some("Desc"));
        let write = created_write(&repository);
        assert_eq!(write.display_title.as_deref(), Some("Title"));
        assert_eq!(write.description.as_deref(), Some("Desc"));
        assert_eq!(write.instructions.as_deref(), Some("Do"));
        assert_eq!(write.metadata.as_deref(), Some(r#"{"tier":2}"#));
        assert_eq!(write.file_name.as_deref(), Some("first.zip"));
        assert_eq!(write.file_content.as_deref(), Some("Zmlyc3Q="));
        assert_eq!(write.file_type.as_deref(), Some("text/plain"));
        assert_eq!(write.created_by, "alice");
        assert_eq!(write.updated_by, "alice");
    });
}

#[test]
fn hosted_handler_create_defaults_a_two_element_tuple_to_zip() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let files = vec![Json::List(vec![
            support::text("first.zip"),
            support::text("Zmlyc3Q="),
        ])];
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: Some(&files),
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap();
        let write = created_write(&repository);
        assert_eq!(write.file_name.as_deref(), Some("first.zip"));
        assert_eq!(write.file_content.as_deref(), Some("Zmlyc3Q="));
        assert_eq!(write.file_type.as_deref(), Some("application/zip"));
    });
}

#[test]
fn hosted_handler_create_keeps_a_null_tuple_type_empty() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let files = vec![Json::List(vec![
            support::text("first.zip"),
            support::text("Zmlyc3Q="),
            Json::Null,
        ])];
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: Some(&files),
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap();
        let write = created_write(&repository);
        assert_eq!(write.file_name.as_deref(), Some("first.zip"));
        assert_eq!(write.file_type, None);
    });
}

#[test]
fn hosted_handler_create_without_files_stores_no_file() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedCreateSkillRequest {
            display_title: Some("Title"),
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap();
        let write = created_write(&repository);
        assert_eq!(write.file_name, None);
        assert_eq!(write.file_content, None);
        assert_eq!(write.file_type, None);
    });
}

#[test]
fn hosted_handler_create_uses_the_primary_scope_of_a_service_account_caller() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(
            r#"{"team_id":"team-9","team_alias":"Team","team_member":{"user_id":"member-1","role":"admin"},"key_alias":"alias","api_key":"api-key","token":"token-key","user_role":"internal_user","organization_id":"org-9","organization_alias":"Org","project_id":"proj-9","project_alias":"Project","end_user_id":"end-9","user_email":"a@example.com"}"#,
        );
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap();
        let write = created_write(&repository);
        assert_eq!(write.created_by, "team:team-9");
        assert_eq!(write.updated_by, "team:team-9");
    });
}

#[test]
fn hosted_handler_create_accepts_a_principal_shaped_caller() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(
            r#"{"principal_type":"human","subject":"alice","auth_method":"api_key","user":{"id":"alice"},"teams":[{"id":"team-1"}],"organization":{"id":"org-1"},"credential_ref":{"key_id":"key-1","token_id":"token-1"}}"#,
        );
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap();
        let write = created_write(&repository);
        assert_eq!(write.created_by, "alice");
    });
}

#[test]
fn hosted_handler_create_reports_missing_identity_as_provider_error() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let request = HostedCreateSkillRequest {
            display_title: Some("Title"),
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: None,
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(
            message,
            "Unable to record skill ownership: caller has no identity scope."
        );
        assert!(synthesized);
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_create_reports_a_repository_failure_as_provider_error() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        repository.update(|state| state.create_failure = true);
        let ops = support::handler(repository);
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(message, "the skill repository failed");
        assert!(synthesized);
    });
}

#[test]
fn hosted_handler_create_rejects_a_malformed_file_tuple() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let files = vec![Json::List(vec![support::text("only.zip")])];
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: Some(&files),
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 400);
        assert_eq!(message, "the files field does not have the declared type");
        assert!(!synthesized);
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_create_rejects_invalid_base64_in_a_file_tuple() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let files = vec![Json::List(vec![
            support::text("first.zip"),
            support::text("not base64!!"),
        ])];
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: Some(&files),
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, _synthesized) = provider_parts(error);
        assert_eq!(status, 400);
        assert_eq!(message, "the files field does not have the declared type");
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_create_rejects_a_non_text_file_type() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let files = vec![Json::List(vec![
            support::text("first.zip"),
            support::text("Zm9v"),
            number(7),
        ])];
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: Some(&files),
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, _synthesized) = provider_parts(error);
        assert_eq!(status, 400);
        assert_eq!(message, "the files field does not have the declared type");
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_create_rejects_a_non_object_caller() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = support::text("alice");
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, _synthesized) = provider_parts(error);
        assert_eq!(status, 400);
        assert_eq!(
            message,
            "the user_api_key_auth field does not have the declared type"
        );
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_create_rejects_a_mistyped_caller_field() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":7}"#);
        let request = HostedCreateSkillRequest {
            display_title: None,
            description: None,
            instructions: None,
            files: None,
            metadata: None,
            user_id: None,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsCreator::create_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, _synthesized) = provider_parts(error);
        assert_eq!(status, 400);
        assert_eq!(
            message,
            "the user_api_key_auth field does not have the declared type"
        );
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_list_forwards_limit_offset_and_caller_scopes() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedListSkillsRequest {
            limit: 15,
            offset: 3,
            user_api_key_auth: Some(&caller),
            litellm_call_id: Some("call-9"),
        };
        let response = HostedSkillsLister::list_skills(&ops, request)
            .await
            .unwrap();
        assert!(response.data.is_empty());
        assert!(!response.has_more);
        assert_eq!(
            repository.effects(),
            vec![Effect::FindMany {
                page: SkillPage {
                    limit: 15,
                    offset: 3,
                },
                created_by: Some(vec!["alice".to_owned(), "user:alice".to_owned()]),
            }]
        );
    });
}

#[test]
fn hosted_handler_list_marks_a_full_page_as_more() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        repository.update(|state| state.page = vec![support::stored_row("alice")]);
        let ops = support::handler(repository);
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedListSkillsRequest {
            limit: 1,
            offset: 0,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let response = HostedSkillsLister::list_skills(&ops, request)
            .await
            .unwrap();
        assert_eq!(response.data.len(), 1);
        assert!(response.has_more);
        assert_eq!(response.next_page, None);
    });
}

#[test]
fn hosted_handler_list_leaves_an_admin_unscoped() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"root","user_role":"proxy_admin"}"#);
        let request = HostedListSkillsRequest {
            limit: 20,
            offset: 0,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        HostedSkillsLister::list_skills(&ops, request)
            .await
            .unwrap();
        assert_eq!(
            repository.effects(),
            vec![Effect::FindMany {
                page: SkillPage {
                    limit: 20,
                    offset: 0,
                },
                created_by: None,
            }]
        );
    });
}

#[test]
fn hosted_handler_list_without_a_caller_is_unscoped() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let request = HostedListSkillsRequest {
            limit: 20,
            offset: 0,
            user_api_key_auth: None,
            litellm_call_id: None,
        };
        HostedSkillsLister::list_skills(&ops, request)
            .await
            .unwrap();
        assert_eq!(
            repository.effects(),
            vec![Effect::FindMany {
                page: SkillPage {
                    limit: 20,
                    offset: 0,
                },
                created_by: None,
            }]
        );
    });
}

#[test]
fn hosted_handler_list_refuses_a_caller_without_scopes() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json("{}");
        let request = HostedListSkillsRequest {
            limit: 20,
            offset: 0,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let response = HostedSkillsLister::list_skills(&ops, request)
            .await
            .unwrap();
        assert!(response.data.is_empty());
        assert!(!response.has_more);
        assert!(repository.effects().is_empty());
    });
}

#[test]
fn hosted_handler_get_returns_the_skill_to_its_owner() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("alice"));
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: Some("call-9"),
        };
        let skill = HostedSkillsHandler::get_skill(&ops, request).await.unwrap();
        assert_eq!(skill.id, support::SKILL_ID);
        assert_eq!(skill.display_title.as_deref(), Some("Stored"));
        assert_eq!(
            repository.effects(),
            vec![Effect::FindUnique(support::SKILL_ID.to_owned())]
        );
    });
}

#[test]
fn hosted_handler_get_accepts_an_api_key_scope() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("key:key-9"));
        let ops = support::handler(repository);
        let caller = caller_json(r#"{"api_key":"key-9","token":"token-9"}"#);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let skill = HostedSkillsHandler::get_skill(&ops, request).await.unwrap();
        assert_eq!(skill.id, support::SKILL_ID);
    });
}

#[test]
fn hosted_handler_get_treats_a_null_caller_as_absent() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("alice"));
        let ops = support::handler(repository);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&Json::Null),
            litellm_call_id: None,
        };
        let skill = HostedSkillsHandler::get_skill(&ops, request).await.unwrap();
        assert_eq!(skill.id, support::SKILL_ID);
    });
}

#[test]
fn hosted_handler_get_accepts_a_principal_shaped_admin() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("team:other"));
        let ops = support::handler(repository);
        let caller = caller_json(
            r#"{"principal_type":"human","subject":"root","auth_method":"api_key","user":{"id":"root"},"roles":["platform_admin"]}"#,
        );
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let skill = HostedSkillsHandler::get_skill(&ops, request)
            .await
            .unwrap();
        assert_eq!(skill.id, support::SKILL_ID);
    });
}

#[test]
fn hosted_handler_get_refuses_a_caller_who_does_not_own_the_skill() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("alice"));
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"bob"}"#);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsHandler::get_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(message, format!("Skill not found: {}", support::SKILL_ID));
        assert!(synthesized);
        assert_eq!(
            repository.effects(),
            vec![Effect::FindUnique(support::SKILL_ID.to_owned())]
        );
    });
}

#[test]
fn hosted_handler_get_reports_a_missing_skill_as_provider_error() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedSkillRequest {
            skill_id: "skill_missing",
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsHandler::get_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(message, "Skill not found: skill_missing");
        assert!(synthesized);
        assert_eq!(
            repository.effects(),
            vec![Effect::FindUnique("skill_missing".to_owned())]
        );
    });
}

#[test]
fn hosted_handler_get_reports_no_database_as_provider_error() {
    support::runtime().block_on(async {
        let ids: Arc<dyn Fn() -> String + Send + Sync> =
            Arc::new(|| "00000000-0000-4000-8000-000000000000".to_owned());
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 1_000.0_f64);
        let store = HostedSkillStore::new(UnavailableRepository, ids, clock).unwrap();
        let ops = HostedSkillHandler {
            ops: HostedSkillOps { store },
        };
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsHandler::get_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(message, NO_DATABASE);
        assert!(synthesized);
    });
}

#[test]
fn hosted_handler_delete_removes_the_skill_for_its_owner() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("alice"));
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"alice"}"#);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: Some("call-9"),
        };
        let deleted = HostedSkillsHandler::delete_skill(&ops, request)
            .await
            .unwrap();
        assert_eq!(deleted.id, support::SKILL_ID);
        assert_eq!(deleted.r#type, "skill_deleted");
        assert_eq!(
            repository.effects(),
            vec![
                Effect::FindUnique(support::SKILL_ID.to_owned()),
                Effect::Delete(support::SKILL_ID.to_owned()),
            ]
        );
    });
}

#[test]
fn hosted_handler_delete_refuses_a_caller_who_does_not_own_the_skill() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::with_row(support::stored_row("alice"));
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"bob"}"#);
        let request = HostedSkillRequest {
            skill_id: support::SKILL_ID,
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsHandler::delete_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(message, format!("Skill not found: {}", support::SKILL_ID));
        assert!(synthesized);
        assert_eq!(
            repository.effects(),
            vec![Effect::FindUnique(support::SKILL_ID.to_owned())]
        );
    });
}

#[test]
fn hosted_handler_delete_reports_a_missing_skill_as_provider_error() {
    support::runtime().block_on(async {
        let repository = ScriptedRepository::default();
        let ops = support::handler(repository.clone());
        let caller = caller_json(r#"{"user_id":"root","user_role":"proxy_admin"}"#);
        let request = HostedSkillRequest {
            skill_id: "skill_missing",
            user_api_key_auth: Some(&caller),
            litellm_call_id: None,
        };
        let error = HostedSkillsHandler::delete_skill(&ops, request)
            .await
            .unwrap_err();
        let (status, message, synthesized) = provider_parts(error);
        assert_eq!(status, 500);
        assert_eq!(message, "Skill not found: skill_missing");
        assert!(synthesized);
        assert_eq!(
            repository.effects(),
            vec![Effect::FindUnique("skill_missing".to_owned())]
        );
    });
}
