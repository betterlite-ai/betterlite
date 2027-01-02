use betterlite_db::daily_spend_sql::bind::SqlBind;
use betterlite_db::lens_repository::database::{
    Database, DatabaseError, ExecuteFuture, QueryFuture, WriterDatabase,
};
use deadpool_postgres::{Object, Pool};

// LiteLLM's WriterDatabase holds one Prisma client, so each Lens call checks a client out of the serving pool
pub struct PoolDatabase {
    pub pool: Pool,
}

// a failed checkout keeps deadpool's own error, apart from the driver errors a query raises
async fn checkout(pool: &Pool) -> Result<WriterDatabase<Object>, DatabaseError> {
    Ok(WriterDatabase {
        writer: pool.get().await.map_err(DatabaseError::Pool)?,
    })
}

impl Database for PoolDatabase {
    fn query_raw<'database>(
        &'database self,
        query: &'database str,
        args: &'database [SqlBind],
    ) -> QueryFuture<'database> {
        Box::pin(async move { checkout(&self.pool).await?.query_raw(query, args).await })
    }

    fn execute_raw<'database>(
        &'database self,
        query: &'database str,
        args: &'database [SqlBind],
    ) -> ExecuteFuture<'database> {
        Box::pin(async move { checkout(&self.pool).await?.execute_raw(query, args).await })
    }
}
