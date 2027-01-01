use betterlite_db::daily_spend_sql::bind::SqlBind;
use betterlite_db::lens_repository::database::{
    Database, DatabaseError, ExecuteFuture, QueryFuture, WriterDatabase,
};
use deadpool_postgres::Pool;

// LiteLLM's WriterDatabase holds one Prisma client, so each Lens call checks a client out of the serving pool
pub struct PoolDatabase {
    pub pool: Pool,
}

impl Database for PoolDatabase {
    fn query_raw<'database>(
        &'database self,
        query: &'database str,
        args: &'database [SqlBind],
    ) -> QueryFuture<'database> {
        Box::pin(async move {
            let writer = self.pool.get().await.map_err(DatabaseError::Pool)?;
            WriterDatabase { writer }.query_raw(query, args).await
        })
    }

    fn execute_raw<'database>(
        &'database self,
        query: &'database str,
        args: &'database [SqlBind],
    ) -> ExecuteFuture<'database> {
        Box::pin(async move {
            let writer = self.pool.get().await.map_err(DatabaseError::Pool)?;
            WriterDatabase { writer }.execute_raw(query, args).await
        })
    }
}
