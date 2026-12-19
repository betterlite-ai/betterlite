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
