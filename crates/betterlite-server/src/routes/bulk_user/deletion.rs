use super::Backend;
use super::audit::Audits;
use super::backend::delete_error;
use super::error::BackendError;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_management::bulk_user_routes::{Call, Failure};
use betterlite_server_management::key_archive::clock::SystemArchiveClock;
use betterlite_server_management::user_bulk_delete::audit::KeyEventDeletedAudit;
use betterlite_server_management::user_bulk_delete::invalidation::AuthBatchInvalidation;
use betterlite_server_management::user_bulk_delete::postgres::PostgresUserBatch;
use betterlite_server_management::user_bulk_delete::service::{ChangeContext, UserBulkDelete};
use betterlite_server_management::user_contracts::bulk_delete::{
    BulkDeleteUserRequest, UserDeleteResult,
};
use std::time::Duration;

pub(super) struct Deletion<'call> {
    pub backend: &'call Backend,
    pub audits: Audits,
    pub jwt: DatabaseJwtMappings,
    pub invalidation: &'call AuthInvalidation,
}

impl Deletion<'_> {
    pub(super) async fn run(
        &self,
        data: &BulkDeleteUserRequest,
        call: &Call<'_>,
        changed_by: Option<&str>,
    ) -> Result<Vec<UserDeleteResult>, Failure<BackendError>> {
        let labels = PrometheusLabelSettings::with_defaults();
        let session = PostgresUserBatch {
            store: &self.backend.stores.writer,
            clock: &SystemArchiveClock,
            timeout: Duration::from_secs(60),
        };
        let key_audit = KeyEventDeletedAudit {
            audit: &self.audits.keys,
        };
        let cache = AuthBatchInvalidation {
            invalidation: self.invalidation,
        };
        let service = UserBulkDelete::<NoOpMetric> {
            session: &session,
            jwt: &self.jwt,
            key_audit: &key_audit,
            user_audit: &self.audits.users,
            invalidation: &cache,
            gauge: None,
            labels: LabelSource::Values {
                settings: &labels,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
        };
        service
            .bulk_delete_users(
                data,
                call.auth,
                &ChangeContext {
                    admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
                    changed_by,
                },
            )
            .await
            .map_err(delete_error)
    }
}
