use std::future::Future;

use futures_util::stream::{self, StreamExt as _};

// _bounded: at most `limit` futures in flight, every outcome kept in input order
pub async fn bounded<F, T, E>(limit: usize, futures: Vec<F>) -> Vec<Result<T, E>>
where
    F: Future<Output = Result<T, E>>,
{
    let mut outcomes: Vec<(usize, Result<T, E>)> = stream::iter(
        futures
            .into_iter()
            .enumerate()
            .map(|(index, future)| async move { (index, future.await) }),
    )
    .buffer_unordered(limit)
    .collect()
    .await;
    outcomes.sort_by_key(|(index, _)| *index);
    outcomes.into_iter().map(|(_, outcome)| outcome).collect()
}
