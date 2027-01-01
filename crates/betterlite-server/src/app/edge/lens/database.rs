use betterlite_db::daily_spend_sql::bind::SqlBind;
use betterlite_db::lens_repository::database::{
    Database, DatabaseError, ExecuteFuture, QueryFuture, WriterDatabase,
};
use deadpool_postgres::{HookError, Pool, PoolError};

// LiteLLM's WriterDatabase holds one Prisma client, so each Lens call checks a client out of the serving pool
pub struct PoolDatabase {
    pub pool: Pool,
}

// the Lens database error only wraps driver errors, so a checkout failure without one is logged and reported as a timeout
pub(crate) fn checkout_error(failure: PoolError) -> DatabaseError {
    match failure {
        PoolError::Backend(source) | PoolError::PostCreateHook(HookError::Backend(source)) => {
            DatabaseError::Query(source)
        }
        PoolError::Timeout(_)
        | PoolError::Closed
        | PoolError::NoRuntimeSpecified
        | PoolError::PostCreateHook(HookError::Message(_)) => {
            tracing::error!(error = %failure, "the Lens repository could not check out a database client");
            DatabaseError::Query(tokio_postgres::Error::__private_api_timeout())
        }
    }
}

impl Database for PoolDatabase {
    fn query_raw<'database>(
        &'database self,
        query: &'database str,
        args: &'database [SqlBind],
    ) -> QueryFuture<'database> {
        Box::pin(async move {
            let writer = self.pool.get().await.map_err(checkout_error)?;
            let session = WriterDatabase { writer };
            session.query_raw(query, args).await
        })
    }

    fn execute_raw<'database>(
        &'database self,
        query: &'database str,
        args: &'database [SqlBind],
    ) -> ExecuteFuture<'database> {
        Box::pin(async move {
            let writer = self.pool.get().await.map_err(checkout_error)?;
            let session = WriterDatabase { writer };
            session.execute_raw(query, args).await
        })
    }
}
