#![cfg(test)]

use std::array::from_fn;
use std::collections::BTreeMap;

use rstest::rstest;

use super::load_microsoft_settings;

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::custom(Some("custom"))]
fn loads_microsoft_settings(#[case] value: Option<&str>) {
    let names = ["EMAIL", "DISPLAY_NAME", "ID", "FIRST_NAME", "LAST_NAME"];
    let env: BTreeMap<String, String> = names
        .into_iter()
        .filter_map(|name| {
            value.map(|text| {
                (
                    format!("MICROSOFT_USER_{name}_ATTRIBUTE"),
                    if text.is_empty() {
                        String::new()
                    } else {
                        format!("{text}_{name}")
                    },
                )
            })
        })
        .collect();
    let loaded = load_microsoft_settings(&env);
    let defaults = [
        "userPrincipalName",
        "displayName",
        "id",
        "givenName",
        "surname",
    ];
    let expected = from_fn::<_, 5, _>(|index| {
        value.filter(|text| !text.is_empty()).map_or_else(
            || defaults[index].to_owned(),
            |text| format!("{text}_{}", names[index]),
        )
    });
    assert_eq!(
        [
            loaded.email,
            loaded.display_name,
            loaded.user_id,
            loaded.first_name,
            loaded.last_name
        ],
        expected
    );
}
