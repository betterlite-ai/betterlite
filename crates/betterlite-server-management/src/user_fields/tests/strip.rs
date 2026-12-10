use betterlite_db::budget_permission_rows::JsonData;

use super::support::{fields, text};
use crate::user_fields::strip::strip_password_from_response;

#[test]
fn strip_password_supported_shapes() {
    let mut top_level = JsonData::Object(fields(&[
        ("password", text("top")),
        ("user_id", text("u1")),
    ]));
    strip_password_from_response(&mut top_level);
    assert_eq!(
        top_level,
        JsonData::Object(fields(&[("user_id", text("u1"))]))
    );

    let mut nested = JsonData::Object(fields(&[
        ("user_id", text("u1")),
        (
            "data",
            JsonData::Object(fields(&[
                ("password", text("nested")),
                ("user_email", text("a@example.com")),
            ])),
        ),
    ]));
    strip_password_from_response(&mut nested);
    assert_eq!(
        nested,
        JsonData::Object(fields(&[
            ("user_id", text("u1")),
            (
                "data",
                JsonData::Object(fields(&[("user_email", text("a@example.com"))])),
            ),
        ]))
    );
}

// only the response object and one object directly under data lose the field
#[test]
fn strip_password_leaves_other_shapes() {
    let deeper = JsonData::Object(fields(&[(
        "data",
        JsonData::Object(fields(&[(
            "user",
            JsonData::Object(fields(&[("password", text("deeper"))])),
        )])),
    )]));
    let mut deeper_after = deeper.clone();
    strip_password_from_response(&mut deeper_after);
    assert_eq!(deeper_after, deeper);

    let mut data_is_text = JsonData::Object(fields(&[("data", text("password"))]));
    strip_password_from_response(&mut data_is_text);
    assert_eq!(
        data_is_text,
        JsonData::Object(fields(&[("data", text("password"))]))
    );

    let mut bare = text("password");
    strip_password_from_response(&mut bare);
    assert_eq!(bare, text("password"));

    let mut array = JsonData::Array(vec![JsonData::Object(fields(&[(
        "password",
        text("in-array"),
    )]))]);
    let array_before = array.clone();
    strip_password_from_response(&mut array);
    assert_eq!(array, array_before);
}
