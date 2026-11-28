use crate::jwt_db_teams::membership::validate_header_team_in_db_membership;

#[test]
fn header_alias_denial_uses_original_value() {
    let error = validate_header_team_in_db_membership(
        "team-resolved",
        &["team-other".to_owned()],
        "my-alias",
    )
    .expect_err("a stored alias is not a stored id");
    let exception = error.into_proxy_exception();
    assert_eq!(exception.code, "403");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(
        exception.message,
        "x-litellm-team-id 'my-alias' does not resolve to a team id or a unique team alias among your team memberships."
    );
    assert!(
        !exception.message.contains("team-resolved"),
        "the denial never names the resolved id"
    );

    let stored = vec!["team-resolved".to_owned()];
    validate_header_team_in_db_membership("team-resolved", &stored, "team-resolved")
        .expect("exact inclusion accepts the team");

    let among_others = vec!["team-other".to_owned(), "team-resolved".to_owned()];
    validate_header_team_in_db_membership("team-resolved", &among_others, "team-resolved")
        .expect("one stored match among several accepts the team");

    let aliases = vec!["my-alias".to_owned()];
    assert!(
        validate_header_team_in_db_membership("team-resolved", &aliases, "my-alias").is_err(),
        "only the stored id counts"
    );
}
