#![cfg(test)]

mod assignment;
mod catalog;
mod delete;
mod effective;
mod json;
mod patch_merge;
mod postgres;
mod ptu;
mod support;

#[tokio::test]
async fn postgres_pinned_rows() {
    let db = postgres::Database::new().await;
    postgres::encrypted_create(&db).await;
    postgres::actor_fallback(&db).await;
    postgres::capability_slot_create(&db).await;
    postgres::no_team_no_create(&db).await;
    postgres::team_public_name_before_internal_name(&db).await;
    postgres::empty_public_name_no_grant(&db).await;
    postgres::team_move_new_internal_name(&db).await;
    postgres::same_team_keeps_internal_name(&db).await;
    postgres::sibling_db_grant_retained(&db).await;
    postgres::first_public_name_add(&db).await;
    postgres::unchanged_name_no_op(&db).await;
    postgres::mirror_pricing_on_read(&db).await;
    postgres::multi_team_delete_ids(&db).await;
    db.teardown().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let db = postgres::Database::new().await;
    postgres::cipher_failure_no_write(&db).await;
    postgres::write_failure_no_grant(&db).await;
    postgres::grant_failure_keeps_row(&db).await;
    postgres::add_before_delete_failure(&db).await;
    postgres::missing_db_warn_skip_rename().await;
    postgres::delete_transaction_rollback(&db).await;
    postgres::publish_failure_after_commit(&db).await;
    postgres::reconcile_lock_before_router_removal(&db).await;
    db.teardown().await;
}
