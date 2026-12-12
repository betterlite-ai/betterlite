use std::collections::BTreeMap;
use std::convert::Infallible;

use super::keys::generate;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, Uri};
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::UserRepository;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::object_permissions::update::set_object_permission;
use betterlite_server_management::user_bulk_create::key::KeyInput;
use betterlite_server_management::user_bulk_create::ports::{
    AuditRow, Collaborators, Identity, KeyResponse, OrganizationCall,
};
use tokio_postgres::Row;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::Backend;
use super::error::CollaboratorError;

pub(super) struct Creation<'call> {
    pub backend: &'call Backend,
    pub invalidation: &'call AuthInvalidation,
}

impl Creation<'_> {
    async fn rows(&self, sql: &str, values: &[String]) -> Result<Vec<Row>, CollaboratorError> {
        let client = self.backend.store.session().await?;
        Ok(client
            .query(sql, &[&values])
            .await
            .map_err(backend::<Infallible>)?)
    }

    async fn json_rows<T, E, F>(
        &self,
        sql: &str,
        values: &[String],
        decode: F,
    ) -> Result<Vec<T>, CollaboratorError>
    where
        T: Send,
        F: Fn(&str) -> Result<T, E> + Send + Sync,
        CollaboratorError: From<E>,
    {
        self.rows(sql, values)
            .await?
            .iter()
            .map(|row| {
                let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
                decode(&text).map_err(CollaboratorError::from)
            })
            .collect()
    }

    async fn identities(
        &self,
        sql: &str,
        values: &[String],
    ) -> Result<Vec<Identity>, CollaboratorError> {
        self.rows(sql, values)
            .await?
            .iter()
            .map(|row| {
                Ok(Identity {
                    user_id: row.try_get(0).map_err(backend::<Infallible>)?,
                    user_email: row.try_get(1).map_err(backend::<Infallible>)?,
                })
            })
            .collect()
    }
}

#[async_trait]
impl Collaborators for Creation<'_> {
    type Error = CollaboratorError;
    fn new_id(&self) -> Uuid {
        (self.backend.dependencies.new_id)()
    }
    fn error_kind(_error: &Self::Error) -> &'static str {
        "BulkUserCollaborator"
    }
    fn http_detail(_error: &Self::Error) -> Option<&JsonData> {
        None
    }

    async fn users_by_ids(&self, ids: &[String]) -> Result<Vec<Identity>, Self::Error> {
        self.identities(
            r#"SELECT user_id,user_email FROM "LiteLLM_UserTable" WHERE user_id = ANY($1::TEXT[])"#,
            ids,
        )
        .await
    }

    async fn users_by_emails(
        &self,
        original_emails: &[String],
    ) -> Result<Vec<Identity>, Self::Error> {
        let emails: Vec<String> = original_emails
            .iter()
            .map(|email| email.to_lowercase())
            .collect();
        self.identities(r#"SELECT user_id,user_email FROM "LiteLLM_UserTable" WHERE LOWER(user_email) = ANY($1::TEXT[])"#, &emails).await
    }

    async fn teams(&self, ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, Self::Error> {
        self.json_rows(
            r#"SELECT row_to_json(t)::text FROM "LiteLLM_TeamTable" t WHERE team_id = ANY($1::TEXT[])"#,
            ids,
            |text| {
                let record = TeamRecord::parse(text.as_bytes())?;
                decode_team_record(record.as_ref())?.ok_or(CollaboratorError::MissingRow)
            },
        ).await
    }

    async fn billable_count(&self) -> Result<u64, Self::Error> {
        let client = self.backend.store.session().await?;
        let repository = UserRepository {
            db: Some(&client),
            writer_db: Some(&client),
            use_writer: true,
        };
        let count = repository.count_billable_users().await?;
        Ok(u64::try_from(count)?)
    }

    async fn set_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), Self::Error> {
        let availability = Availability::default();
        let prisma = PrismaClient {
            writer: self.backend.store.as_ref(),
            reader: self.backend.store.as_ref(),
            availability: &availability,
        };
        set_object_permission(fields, Some(prisma), &[]).await?;
        Ok(())
    }

    async fn generate_key(&self, input: KeyInput<'_>) -> Result<KeyResponse, Self::Error> {
        generate(self, &input).await
    }

    async fn add_organization(&self, call: OrganizationCall<'_>) -> Result<(), Self::Error> {
        let projection = Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        };
        let context = AuthContext {
            principal: principal_from_key(call.caller, projection),
        };
        let payload = serde_json::to_vec(&call.request)?;
        let mut request = Request::new(Body::from(payload));
        *request.method_mut() = Method::POST;
        *request.uri_mut() = Uri::from_static("/organization/member_add");
        request.extensions_mut().insert(context);
        let response = self
            .backend
            .organizations
            .clone()
            .oneshot(request)
            .await
            .unwrap_or_else(|never| match never {});
        if !response.status().is_success() {
            return Err(CollaboratorError::Organization {
                status: response.status().as_u16(),
            });
        }
        Ok(())
    }

    async fn audit_rows(&self, ids: &[String]) -> Result<Vec<AuditRow>, Self::Error> {
        self.json_rows(
            r#"SELECT row_to_json(u)::text FROM "LiteLLM_UserTable" u WHERE user_id = ANY($1::TEXT[]) ORDER BY user_id"#,
            ids,
            |text| serde_json::from_str::<AuditRow>(text).map_err(CollaboratorError::from),
        ).await
    }
}
