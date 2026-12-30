use betterlite_openapi::document_builder::title_case;
use betterlite_openapi::schema_transforms::tree::{JsonObject, JsonTree};
use serde_json::Number;

use self::fields::DEFINITIONS;

mod fields;
mod tests;

const REF_PREFIX: &str = "#/components/schemas/";

// One pydantic field type, as GenerateJsonSchema renders it for a request body
enum Node {
    Any,
    Plain(&'static str),
    DateTime,
    Bounded(&'static str, &'static [(&'static str, u64)]),
    Choice(&'static [&'static str]),
    Ref(&'static str),
    List(&'static Self),
    Map(&'static Self),
    // RouterWeightIdentifier keys: a pattern and a minimum length on every key
    Keyed(&'static Self),
    Either(&'static [Self]),
}

// A field's pydantic default; every optional field is also nullable
enum Fill {
    Required,
    Null,
    EmptyList,
    EmptyMap,
    Zero,
    False,
    Text(&'static str),
}

type Field = (&'static str, Node, Fill, Option<&'static str>);

enum Shape {
    Model(&'static [Field]),
    Enum(&'static [&'static str]),
}

struct Definition {
    name: &'static str,
    description: Option<&'static str>,
    shape: Shape,
}

// GenerateKeyRequest and every model and enum it references, by component name in FastAPI's sorted order
pub(crate) fn generate_key_components() -> Vec<(&'static str, JsonObject)> {
    DEFINITIONS
        .iter()
        .map(|definition| (definition.name, definition_schema(definition)))
        .collect()
}

fn definition_schema(definition: &Definition) -> JsonObject {
    let mut schema = match definition.shape {
        Shape::Model(fields) => model_schema(fields),
        Shape::Enum(values) => node_schema(&Node::Choice(values)),
    };
    if let Some(text) = definition.description {
        schema.insert("description".to_owned(), JsonTree::Text(text.to_owned()));
    }
    schema.insert(
        "title".to_owned(),
        JsonTree::Text(definition.name.to_owned()),
    );
    schema.sort_keys();
    schema
}

fn model_schema(fields: &[Field]) -> JsonObject {
    let properties = fields
        .iter()
        .map(|field| (field.0.to_owned(), JsonTree::Object(property(field))))
        .collect();
    let required: Vec<JsonTree> = fields
        .iter()
        .filter(|field| matches!(field.2, Fill::Required))
        .map(|field| JsonTree::Text(field.0.to_owned()))
        .collect();
    let mut schema = JsonObject::from([("properties".to_owned(), JsonTree::Object(properties))]);
    if !required.is_empty() {
        schema.insert("required".to_owned(), JsonTree::Array(required));
    }
    schema.insert("type".to_owned(), JsonTree::Text("object".to_owned()));
    schema
}

fn property(field: &Field) -> JsonObject {
    let (name, node, fill, description) = field;
    let mut property = node_schema(node);
    if let Some(default) = default_value(fill) {
        let null = JsonObject::from([("type".to_owned(), JsonTree::Text("null".to_owned()))]);
        let options = vec![JsonTree::Object(property), JsonTree::Object(null)];
        property = JsonObject::from([
            ("anyOf".to_owned(), JsonTree::Array(options)),
            ("default".to_owned(), default),
        ]);
    }
    if let Some(text) = description {
        property.insert("description".to_owned(), JsonTree::Text((*text).to_owned()));
    }
    // pydantic gives no title to a field whose schema is a reference to a model or an enum
    if !matches!(node, Node::Ref(_)) {
        let title = title_case(&name.replace('_', " "));
        property.insert("title".to_owned(), JsonTree::Text(title));
    }
    property.sort_keys();
    property
}

fn default_value(fill: &Fill) -> Option<JsonTree> {
    match fill {
        Fill::Required => None,
        Fill::Null => Some(JsonTree::Null),
        Fill::EmptyList => Some(JsonTree::Array(Vec::new())),
        Fill::EmptyMap => Some(JsonTree::Object(JsonObject::new())),
        Fill::Zero => Some(JsonTree::Number(Number::from(0_u8))),
        Fill::False => Some(JsonTree::Flag(false)),
        Fill::Text(value) => Some(JsonTree::Text((*value).to_owned())),
    }
}

fn node_schema(node: &Node) -> JsonObject {
    match node {
        Node::Any => JsonObject::new(),
        Node::Plain(kind) => typed(kind, Vec::new()),
        Node::DateTime => typed(
            "string",
            vec![("format", JsonTree::Text("date-time".to_owned()))],
        ),
        Node::Bounded(kind, bounds) => bounded_schema(kind, bounds),
        Node::Choice(values) => {
            let names = values
                .iter()
                .map(|value| JsonTree::Text((*value).to_owned()))
                .collect();
            typed("string", vec![("enum", JsonTree::Array(names))])
        }
        Node::Ref(name) => JsonObject::from([(
            "$ref".to_owned(),
            JsonTree::Text(format!("{REF_PREFIX}{name}")),
        )]),
        Node::List(items) => typed(
            "array",
            vec![("items", JsonTree::Object(node_schema(items)))],
        ),
        Node::Map(values) => typed("object", vec![("additionalProperties", map_values(values))]),
        Node::Keyed(values) => keyed_schema(values),
        Node::Either(options) => any_of_schema(options),
    }
}

fn bounded_schema(kind: &str, bounds: &[(&str, u64)]) -> JsonObject {
    let keywords = bounds
        .iter()
        .map(|(keyword, bound)| (*keyword, JsonTree::Number(Number::from(*bound))))
        .collect();
    typed(kind, keywords)
}

fn any_of_schema(options: &[Node]) -> JsonObject {
    let schemas = options
        .iter()
        .map(|option| JsonTree::Object(node_schema(option)))
        .collect();
    JsonObject::from([("anyOf".to_owned(), JsonTree::Array(schemas))])
}

// pydantic sorts a schema's keywords, and "type" sorts after every keyword these nodes carry
fn typed(kind: &str, keywords: Vec<(&str, JsonTree)>) -> JsonObject {
    let mut schema: JsonObject = keywords
        .into_iter()
        .map(|(keyword, value)| (keyword.to_owned(), value))
        .collect();
    schema.insert("type".to_owned(), JsonTree::Text(kind.to_owned()));
    schema
}

// a dict with values of any type allows any value, which pydantic writes as true
fn map_values(values: &Node) -> JsonTree {
    let value_schema = node_schema(values);
    if value_schema.is_empty() {
        JsonTree::Flag(true)
    } else {
        JsonTree::Object(value_schema)
    }
}

fn keyed_schema(values: &Node) -> JsonObject {
    let pattern = JsonObject::from([(r"\S".to_owned(), JsonTree::Object(node_schema(values)))]);
    let names = JsonObject::from([("minLength".to_owned(), JsonTree::Number(Number::from(1_u8)))]);
    typed(
        "object",
        vec![
            ("patternProperties", JsonTree::Object(pattern)),
            ("propertyNames", JsonTree::Object(names)),
        ],
    )
}
