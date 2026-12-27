use std::convert::Infallible;
use std::sync::Arc;

use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::access::{KEY_TABLE, TEAM_TABLE};
use betterlite_policy::validation::lookup::{AliasDatabase, ModelRouter};

use crate::proxy_router::handle::RouterHandle;

pub(super) struct Aliases(pub(super) Arc<PostgresStore>);

impl Aliases {
    async fn exists(&self, sql: &str, alias: &str) -> Result<bool, DbError> {
        let session = self.0.session().await?;
        let row = session.query_opt(sql, &[&alias]).await.map_err(backend)?;
        Ok(row.is_some())
    }
}

impl AliasDatabase for Aliases {
    type Error = DbError;

    async fn team_alias_exists(&self, team_alias: &str) -> Result<bool, DbError> {
        let sql = format!(r#"SELECT 1 FROM "{TEAM_TABLE}" WHERE team_alias = $1 LIMIT 1"#);
        self.exists(&sql, team_alias).await
    }

    async fn key_alias_exists(&self, key_alias: &str) -> Result<bool, DbError> {
        let sql = format!(r#"SELECT 1 FROM "{KEY_TABLE}" WHERE key_alias = $1 LIMIT 1"#);
        self.exists(&sql, key_alias).await
    }
}

// Database sync may install the router after the routes are mounted.
pub(super) struct Models(pub(super) Arc<RouterHandle>);

impl ModelRouter for Models {
    type Error = Infallible;

    fn has_model_name(&self, model: &str) -> Result<bool, Infallible> {
        Ok(self
            .0
            .get()
            .is_none_or(|router| router.catalog_snapshot().model_names.contains(model)))
    }

    fn has_pattern_deployments(&self, model: &str) -> Result<bool, Infallible> {
        let Some(router) = self.0.get() else {
            return Ok(true);
        };
        let provider = (router.inferred)(model);
        let catalog = router.catalog_snapshot();
        Ok(catalog
            .pattern_router
            .get_pattern(model, provider.as_deref())
            .is_some())
    }
}
