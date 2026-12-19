#![cfg(test)]

use super::*;

#[rstest]
#[case::users("/scim/v2/Users")]
#[case::user("/scim/v2/Users/u_new")]
#[case::groups("/scim/v2/Groups")]
#[case::group("/scim/v2/Groups/t_new")]
#[tokio::test]
async fn scim_directory_reads_every_route_requires_a_key(#[case] uri: &str) {
    let response = send(routes(None), request(uri)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#
        )
    );
}

#[rstest]
#[case::start_index_range(
    "/scim/v2/Users?startIndex=0",
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","startIndex"],"msg":"Input should be greater than or equal to 1"}]}"#
)]
#[case::count_range(
    "/scim/v2/Groups?count=-1",
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","count"],"msg":"Input should be greater than or equal to 0"}]}"#
)]
#[case::count_type(
    "/scim/v2/Users?count=abc",
    r#"{"detail":[{"type":"int_parsing","loc":["query","count"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
)]
#[case::start_index_type(
    "/scim/v2/Groups?startIndex=abc",
    r#"{"detail":[{"type":"int_parsing","loc":["query","startIndex"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
)]
#[tokio::test]
async fn scim_directory_reads_invalid_pages_are_validation_details(
    #[case] uri: &str,
    #[case] expected: &str,
) {
    let response = send(routes(None), authorized(uri)).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response_json(response).await, json(expected));
}

#[rstest]
#[case::users("/scim/v2/Users")]
#[case::user("/scim/v2/Users/u_new")]
#[case::groups("/scim/v2/Groups")]
#[case::group("/scim/v2/Groups/t_new")]
#[tokio::test]
async fn scim_directory_reads_routes_without_a_database_report_it(#[case] uri: &str) {
    let response = send(routes(None), authorized(uri)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"No database connected","type":"internal_server_error","param":null,"code":"500"}}"#
        )
    );
}

#[tokio::test]
async fn scim_directory_reads_users_route_serves_a_scim_page() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Users?count=1")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/scim+json"))
    );
    let body = response_json(response).await;
    assert_eq!(walk(&body, &["totalResults"]), &json("5"));
    assert_eq!(walk(&body, &["startIndex"]), &json("1"));
    assert_eq!(walk(&body, &["itemsPerPage"]), &json("1"));
    assert_eq!(
        walk(&items(walk(&body, &["Resources"]))[0], &["id"]),
        &json("\"u_null\"")
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_users_route_defaults_without_a_query() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Users")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(walk(&body, &["totalResults"]), &json("5"));
    assert_eq!(walk(&body, &["startIndex"]), &json("1"));
    assert_eq!(walk(&body, &["itemsPerPage"]), &json("5"));
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_route_serves_scim_json() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Groups/t_new")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/scim+json"))
    );
    let body = response_json(response).await;
    assert_eq!(walk(&body, &["displayName"]), &json("\"alpha\""));
    let members = items(walk(&body, &["members"]));
    assert_eq!(members.len(), 2);
    assert_eq!(walk(&members[1], &["display"]), &json("\"ghost\""));
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_user_route_reports_a_missing_id() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Users/nope")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"User not found with ID: nope","type":"internal_server_error","param":null,"code":"404"}}"#
        )
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_groups_route_reports_a_split_filter() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(
        application,
        authorized("/scim/v2/Groups?filter=displayName+eq"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"list index out of range","type":"internal_server_error","param":null,"code":"500"}}"#
        )
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_route_reports_a_missing_alias() {
    let (fixture, pool) = null_alias_database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Groups/t_null")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"a team without team_alias has no SCIM displayName","type":"internal_server_error","param":null,"code":"500"}}"#
        )
    );
    close(fixture, pool).await;
}

#[rstest]
fn replays_the_scim_list_query_corpus(#[files("fuzz/corpus/scim_list_query/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let decoded = decode_scim_list_query(&bytes)
        .unwrap_or_else(|error| panic!("{} is not a list query: {error}", path.display()));
    assert!(decoded.start_index >= 1);
    let (offset, limit) = decoded.window();
    assert_eq!(
        offset,
        i64::try_from(decoded.start_index.saturating_sub(1)).unwrap_or(i64::MAX)
    );
    assert_eq!(
        limit,
        i64::try_from(decoded.count.min(SCIM_MAX_PAGE_SIZE)).unwrap_or(i64::MAX)
    );
    assert!((0..=100).contains(&limit));
}

#[test]
fn scim_directory_reads_user_row_errors_keep_the_user_decoder_context() {
    let error = user_record_failure(UserRecordError::NotAnObject);
    assert_eq!(error.to_string(), "the user lookup failed");
}

#[test]
fn scim_directory_reads_team_row_errors_keep_the_team_decoder_context() {
    let error = team_record_failure(TeamRecordError::NotAnObject);
    assert_eq!(error.to_string(), "the team lookup failed");
}
