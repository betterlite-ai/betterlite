use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_secret_managers::secret_contracts::options::{
    SecretRotation, SecretTags, SecretWrite,
};
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyMap;
use secrecy::{ExposeSecret as _, SecretString};

fn stored_params(optional_params: Option<&StoredKeyMap>) -> JsonValue {
    match optional_params {
        Some(map) => JsonValue::Object(map.clone()),
        None => JsonValue::Null,
    }
}

fn tags_json(tags: Option<&SecretTags>) -> JsonValue {
    match tags {
        None => JsonValue::Null,
        Some(SecretTags::Mapping(entries)) => JsonValue::Object(
            entries
                .iter()
                .map(|(name, value)| (name.clone(), JsonValue::String(value.clone())))
                .collect(),
        ),
        Some(SecretTags::List(items)) => JsonValue::Array(
            items
                .iter()
                .map(|tag| {
                    let mut entry = JsonObject::new();
                    entry.insert(String::from("Key"), JsonValue::String(tag.key.clone()));
                    entry.insert(String::from("Value"), JsonValue::String(tag.value.clone()));
                    JsonValue::Object(entry)
                })
                .collect(),
        ),
    }
}

pub(super) fn named_keywords(
    secret_name: &str,
    optional_params: Option<&StoredKeyMap>,
) -> JsonObject {
    let mut keywords = JsonObject::new();
    keywords.insert(
        String::from("secret_name"),
        JsonValue::String(secret_name.to_owned()),
    );
    keywords.insert(
        String::from("optional_params"),
        stored_params(optional_params),
    );
    keywords
}

pub(super) fn write_keywords(write: &SecretWrite<'_, StoredKeyMap>) -> JsonObject {
    let mut keywords = named_keywords(write.secret_name, write.options.optional_params);
    keywords.insert(
        String::from("secret_value"),
        JsonValue::String(write.secret_value.expose_secret().to_owned()),
    );
    keywords.insert(
        String::from("description"),
        write
            .description
            .map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned())),
    );
    keywords.insert(String::from("tags"), tags_json(write.tags));
    keywords
}

pub(super) fn rotate_keywords(rotation: &SecretRotation<'_, StoredKeyMap>) -> JsonObject {
    let mut keywords = JsonObject::new();
    keywords.insert(
        String::from("current_secret_name"),
        JsonValue::String(rotation.current_secret_name.to_owned()),
    );
    keywords.insert(
        String::from("new_secret_name"),
        JsonValue::String(rotation.new_secret_name.to_owned()),
    );
    keywords.insert(
        String::from("new_secret_value"),
        JsonValue::String(rotation.new_secret_value.expose_secret().to_owned()),
    );
    keywords.insert(
        String::from("optional_params"),
        stored_params(rotation.options.optional_params),
    );
    keywords
}
