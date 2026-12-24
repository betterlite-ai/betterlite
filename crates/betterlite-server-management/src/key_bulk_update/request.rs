use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::bulk::BulkUpdateKeyRequest;
use betterlite_server_base::key_fields::decode::{TypedValue, decode_group, to_object};
use betterlite_server_base::key_fields::error::DecodeError;
use secrecy::SecretString;

pub struct Item {
    pub key: SecretString,
    pub fields: TypedValue,
}

pub fn ordinary(input: &TypedValue) -> Result<Vec<Item>, DecodeError> {
    let fields = input.object()?;
    let validated: BulkUpdateKeyRequest = decode_group(&fields)?;
    let Some(JsonData::Array(originals)) = fields.get("keys") else {
        return Err(DecodeError::NotAnObject);
    };
    let mut items = Vec::with_capacity(validated.keys.len());
    for (item, original) in validated.keys.into_iter().zip(originals) {
        let JsonData::Object(supplied) = original else {
            return Err(DecodeError::NotAnObject);
        };
        let mut projected = to_object(&item)?;
        // B770 validates the values; the shared decoded document retains the fields_set its bulk record loses.
        projected.retain(|name, _value| supplied.contains_key(name));
        items.push(Item {
            key: item.key,
            fields: TypedValue {
                json: JsonData::Object(projected),
            },
        });
    }
    Ok(items)
}
