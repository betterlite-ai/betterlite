#![cfg(test)]

use super::{MemberPath, decode_scim_member_path, parse_member_entries};
use rstest::rstest;
use std::{fs, path::PathBuf};

#[rstest]
#[case::unquoted("groups[value eq id]")]
#[case::mismatch("groups[value eq 'id\"]")]
#[case::empty("groups[value eq '']")]
#[case::escaped_end(r"groups[value eq 'id\']")]
#[case::trailing("groups[value eq 'id'].value")]
#[case::leading("extra groups[value eq 'id']")]
#[case::attribute("members[value eq 'id']")]
#[case::field("groups[display eq 'id']")]
#[case::operator("groups[value ne 'id']")]
#[case::space("groups[value eq'id']")]
#[case::newline("groups[value eq 'a\\\nb']")]
#[case::missing("groups")]
fn rejects_malformed_filters(#[case] path: &str) {
    assert!(decode_scim_member_path(path.as_bytes(), MemberPath::Groups).is_empty());
}

#[test]
fn filters_keep_case_and_unescape() {
    let path = br#" gROups [ VaLue  EQ "My\"Id\\a\!" ] "#;
    assert_eq!(
        decode_scim_member_path(path, MemberPath::Groups),
        ["My\"Id\\a!"]
    );
    let member = "\u{1c}MEMBERS[VALUE\teq\n'ü\\'ser']";
    assert_eq!(
        decode_scim_member_path(member.as_bytes(), MemberPath::Members),
        ["ü'ser"]
    );
    assert!(decode_scim_member_path(path, MemberPath::Members).is_empty());
    assert!(decode_scim_member_path(b"\xff", MemberPath::Groups).is_empty());
}

#[rstest]
fn replays_the_scim_member_path_corpus(#[files("fuzz/corpus/scim_member_path/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_scim_member_path(&bytes, MemberPath::Members));
    drop(decode_scim_member_path(&bytes, MemberPath::Groups));
}

#[test]
fn parses_members_and_preserves_group_types() {
    let entries = serde_json::from_str(
        r#"["a","",{"value":7,"display":false,"type":"Group"},
        {"value":true,"type":3,"display":null},{"value":["a",true,null]},null,false,2,[],
        {"value":0},{"value":""},{"value":false},{"value":[]},{"value":{}},{}]"#,
    )
    .unwrap();
    let members = parse_member_entries(&entries).unwrap();
    let ids: Vec<_> = members.iter().map(|member| member.value.as_str()).collect();
    assert_eq!(ids, ["a", "", "7", "True", "['a', True, None]"]);
    assert_eq!(members[2].display.as_deref(), Some("False"));
    assert_eq!(members[2].kind.0.as_deref(), Some("Group"));
    assert_eq!(members[3].kind.0, None);
    assert_eq!(members[3].display, None);
    let single = serde_json::from_str(r#"{"value":"U","display":"Name"}"#).unwrap();
    assert_eq!(
        parse_member_entries(&single).unwrap()[0].display.as_deref(),
        Some("Name")
    );
}

use super::projection::{Changes, PatchError, apply_patch};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_server_management::scim_records::patch::Patch;

fn project(ops: &str) -> Result<Changes, PatchError> {
    let patch: Patch = serde_json::from_str(&format!(r#"{{"Operations":{ops}}}"#)).unwrap();
    let metadata = serde_json::from_str(r#"{"scim_metadata":{"familyName":"Old","other":1},"custom":4,"scim_roles":[{"value":"old"}]}"#).unwrap();
    apply_patch(metadata, &["team".to_owned()], &patch)
}

#[test]
fn pathless_fields_and_named_metadata() {
    let result = project(r#"[
        {"op":"Add","value":{"Groups":["bad"],"ignored":3,"name.givenName":"bad","roles.foo":"bad",
            "NAME":{"familyNAME":"new","formatted":"bad"},"Active":"TrUe","displayName":2,"externalID":"id"}},
        {"op":"remove","path":"CUSTOM"},
        {"op":"replace","path":"Foo.Bar","value":{"nested":false}},
        {"op":"add","path":"NAME.givenName","value":true},
        {"op":"remove","path":"displayName"}
    ]"#).unwrap();
    assert_eq!(result.teams, ["team"]);
    assert_eq!(result.user_alias.unwrap().0, None);
    assert_eq!(result.sso_user_id.unwrap().0.as_deref(), Some("id"));
    let expected: Payload = serde_json::from_str(r#"{"scim_metadata":{"familyName":"new","givenName":"True","other":1},"scim_active":true,"foo.bar":{"nested":false},"scim_roles":[{"value":"old"}]}"#).unwrap();
    assert_eq!(result.metadata, expected);
}

#[test]
fn removes_names_and_columns() {
    let result = project(
        r#"[
        {"op":"replace","path":"displayName","value":"Alias"},
        {"op":"remove","path":"externalID"},
        {"op":"remove","value":{"name":{"givenName":null,"familyName":null},"roles":null}},
        {"op":"replace","path":"active","value":"true "},
        {"op":"add","value":2}
    ]"#,
    )
    .unwrap();
    assert_eq!(result.user_alias.unwrap().0.as_deref(), Some("Alias"));
    assert_eq!(result.sso_user_id.unwrap().0, None);
    assert_eq!(
        result.metadata,
        serde_json::from_str::<Payload>(
            r#"{"scim_metadata":{"other":1},"scim_active":false,"custom":4,"":2}"#
        )
        .unwrap()
    );
}

#[test]
fn groups_use_filters_only_without_values() {
    let result = project(
        r#"[
        {"op":"replace","path":"externalId","value":false},
        {"op":"add","path":"groups","value":["A","A",{"value":"B"}]},
        {"op":"remove","path":"groups[value eq 'A']","value":[]},
        {"op":"remove","path":"GrOups[value eq 'B']"},
        {"op":"remove","path":"groups[value eq 'team']","value":"missing"},
        {"op":"add","path":"groups","value":"c"}
    ]"#,
    )
    .unwrap();
    assert_eq!(result.teams, ["A", "c", "team"]);
    assert_eq!(result.sso_user_id.unwrap().0.as_deref(), Some("False"));
}

#[test]
fn last_group_replace_wins() {
    let result = project(
        r#"[
        {"op":"replace","path":"groups","value":["first"]},
        {"op":"replace","path":"Groups","value":"last"},
        {"op":"remove","path":"groups","value":"last"},
        {"op":"add","path":"groups","value":"later"}
    ]"#,
    )
    .unwrap();
    assert_eq!(result.teams, ["last"]);
    assert!(
        project(r#"[{"op":"replace","path":"groups"}]"#)
            .unwrap()
            .teams
            .is_empty()
    );
}

#[test]
fn whole_attributes_normalize_and_keep_duplicates() {
    let result = project(r#"[
        {"op":"add","path":"roles","value":["old",{"primary":"yes","value":null,"extra":2,"drop":null}]},
        {"op":"add","value":{"entitlements":"old"}},
        {"op":"replace","path":"ENTITLEMENTS","value":[]}
    ]"#).unwrap();
    assert_eq!(
        result.metadata.0["scim_roles"],
        serde_json::from_str::<JsonData>(
            r#"[{"value":"old"},{"value":"old"},{"primary":true,"extra":2}]"#
        )
        .unwrap()
    );
    assert_eq!(
        result.metadata.0["scim_entitlements"],
        JsonData::Array(Vec::new())
    );
}

#[rstest]
#[case::filtered(r#"[{"op":"remove","path":"roles[value eq 'x']"}]"#)]
#[case::subfield(r#"[{"op":"replace","path":"entitlements.value","value":"x"}]"#)]
#[case::no_add(r#"[{"op":"add","path":"roles"}]"#)]
#[case::no_replace(r#"[{"op":"replace","value":{"entitlements":null}}]"#)]
#[case::bad_list(r#"[{"op":"add","value":{"roles":["ok",1]}}]"#)]
#[case::bad_entry(r#"[{"op":"add","path":"entitlements","value":{"value":true}}]"#)]
fn rejects_invalid_attributes(#[case] operations: &str) {
    project(operations).unwrap_err();
}
