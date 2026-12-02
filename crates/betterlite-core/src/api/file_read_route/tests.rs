#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::files::records::{
    FileKind, FileObject, FilePage, FileStatus, FilesPurpose, ListKind,
};
use serde_json::to_string;

use crate::api::file_provider_read::target::FileListing;

use super::{
    FileMetadata, FilePageBody, ListedResponse, ProviderHints, ProviderSelection, TargetSelection,
    built_page, restore_file_id, select_provider, select_target,
};

fn file(id: &str) -> FileObject {
    FileObject {
        id: id.to_owned(),
        bytes: 3,
        created_at: 1,
        filename: String::from("a.txt"),
        object: FileKind::File,
        purpose: FilesPurpose::Assistants,
        status: Some(FileStatus::Uploaded),
        expires_at: None,
        status_details: None,
    }
}

fn text(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

#[test]
fn selects_path_then_header_then_query_then_body_then_fallback() {
    let body = text("body-provider");
    let all = ProviderHints {
        path: Some("path-provider"),
        header: Some("header-provider"),
        query: Some("query-provider"),
        body: Some(&body),
    };
    assert_eq!(
        select_provider(all, Some("openai")),
        ProviderSelection::Named(String::from("path-provider"))
    );
    let without_path = ProviderHints { path: None, ..all };
    assert_eq!(
        select_provider(without_path, Some("openai")),
        ProviderSelection::Named(String::from("header-provider"))
    );
    let query_only = ProviderHints {
        header: None,
        ..without_path
    };
    assert_eq!(
        select_provider(query_only, Some("openai")),
        ProviderSelection::Named(String::from("query-provider"))
    );
    let body_only = ProviderHints {
        query: None,
        ..query_only
    };
    assert_eq!(
        select_provider(body_only, Some("openai")),
        ProviderSelection::Named(String::from("body-provider"))
    );
    let empty = ProviderHints::default();
    assert_eq!(
        select_provider(empty, Some("openai")),
        ProviderSelection::Named(String::from("openai"))
    );
    assert_eq!(select_provider(empty, None), ProviderSelection::Missing);
}

#[test]
fn falsy_provider_hints_fall_through() {
    let empty_body = text("");
    let hints = ProviderHints {
        path: Some(""),
        header: Some(""),
        query: Some(""),
        body: Some(&empty_body),
    };
    assert_eq!(
        select_provider(hints, Some("openai")),
        ProviderSelection::Named(String::from("openai"))
    );
    let null = JsonValue::Null;
    let with_null = ProviderHints {
        body: Some(&null),
        ..hints
    };
    assert_eq!(
        select_provider(with_null, Some("openai")),
        ProviderSelection::Named(String::from("openai"))
    );
}

#[test]
fn a_truthy_non_text_body_provider_is_not_a_name() {
    let number = JsonValue::from(7_i32);
    let hints = ProviderHints {
        body: Some(&number),
        ..ProviderHints::default()
    };
    assert_eq!(
        select_provider(hints, Some("openai")),
        ProviderSelection::NotText(JsonValue::from(7_i32))
    );
}

#[test]
fn target_names_are_not_trimmed_and_need_exactly_one() {
    assert_eq!(select_target(None), TargetSelection::Missing);
    assert_eq!(select_target(Some("")), TargetSelection::Missing);
    assert_eq!(select_target(Some(" m ")), TargetSelection::One(" m "));
    assert_eq!(select_target(Some("a,b")), TargetSelection::Many);
    assert_eq!(select_target(Some("a,")), TargetSelection::Many);
    assert_eq!(select_target(Some(",")), TargetSelection::Many);
}

#[test]
fn native_list_becomes_a_constructed_page() {
    let first = file("f");
    let second = file("g");
    let page = FilePageBody::from(FileListing::Files(vec![first, second]));
    assert_eq!(
        page,
        FilePageBody::Built(built_page(vec![file("f"), file("g")]))
    );
    let text = to_string(&page).unwrap();
    assert_eq!(
        text,
        r#"{"object":"list","data":[{"id":"f","bytes":3,"created_at":1,"filename":"a.txt","object":"file","purpose":"assistants","status":"uploaded","expires_at":null,"status_details":null},{"id":"g","bytes":3,"created_at":1,"filename":"a.txt","object":"file","purpose":"assistants","status":"uploaded","expires_at":null,"status_details":null}],"first_id":"f","last_id":"g","has_more":false}"#
    );
}

#[test]
fn empty_native_list_has_null_cursors() {
    let page = FilePageBody::from(FileListing::Files(Vec::new()));
    let text = to_string(&page).unwrap();
    assert_eq!(
        text,
        r#"{"object":"list","data":[],"first_id":null,"last_id":null,"has_more":false}"#
    );
}

#[test]
fn a_passed_page_keeps_its_own_fields() {
    let page = FilePage {
        object: Some(ListKind::List),
        data: vec![file("f")],
        has_more: Some(true),
        first_id: Some(String::from("f")),
        last_id: None,
    };
    let body = FilePageBody::from(FileListing::Page(Box::new(page)));
    let text = to_string(&body).unwrap();
    assert_eq!(
        text,
        r#"{"object":"list","data":[{"id":"f","bytes":3,"created_at":1,"filename":"a.txt","object":"file","purpose":"assistants","status":"uploaded","expires_at":null,"status_details":null}],"has_more":true,"first_id":"f"}"#
    );
}

#[test]
fn metadata_writes_nullable_fields_as_null() {
    let text = to_string(&FileMetadata::from(&file("f"))).unwrap();
    assert_eq!(
        text,
        r#"{"id":"f","bytes":3,"created_at":1,"filename":"a.txt","object":"file","purpose":"assistants","status":"uploaded","expires_at":null,"status_details":null}"#
    );
}

#[test]
fn restores_the_requested_id_when_the_original_is_truthy() {
    let mut returned = file("decoded");
    restore_file_id(&mut returned, "file-encoded", Some("file-decoded"));
    assert_eq!(returned.id, "file-encoded");
}

#[test]
fn leaves_an_empty_returned_id_empty() {
    let mut returned = file("");
    restore_file_id(&mut returned, "file-encoded", Some("file-decoded"));
    assert_eq!(returned.id, "");
    let mut untouched = file("decoded");
    restore_file_id(&mut untouched, "file-encoded", None);
    assert_eq!(untouched.id, "decoded");
    let mut empty_original = file("decoded");
    restore_file_id(&mut empty_original, "file-encoded", Some(""));
    assert_eq!(empty_original.id, "decoded");
}

#[test]
fn a_file_listing_serializes_as_a_page_or_a_file() {
    let page = ListedResponse::Page(FilePageBody::from(FileListing::Files(Vec::new())));
    assert!(
        to_string(&page)
            .unwrap()
            .starts_with("{\"object\":\"list\"")
    );
    let single = ListedResponse::File(FileMetadata::from(&file("f")));
    assert!(to_string(&single).unwrap().starts_with("{\"id\":\"f\""));
}
