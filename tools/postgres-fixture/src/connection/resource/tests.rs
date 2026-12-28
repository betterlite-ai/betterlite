#![cfg(test)]

use super::Resource;

#[test]
fn clones_use_file_copy_and_quote_both_names() {
    let resource = Resource("test\"db".to_owned());
    assert_eq!(
        resource.create_statement("source\"db"),
        r#"CREATE DATABASE "test""db" TEMPLATE "source""db" STRATEGY FILE_COPY"#
    );
}
