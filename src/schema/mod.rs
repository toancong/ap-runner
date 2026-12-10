//! JSON Schema types for tool input and structured output: `illuminate/json-schema` and Laravel
//! AI's `ObjectSchema`.

mod json_schema;
pub mod normalizer;

pub use json_schema::{JsonSchema, Properties, Type};

use rand::RngExt;
use serde_json::{Map, Value, json};

/// An object schema with additional properties disabled at every level: `Laravel\Ai\ObjectSchema`.
///
/// ```
/// use laravel_ai::schema::{JsonSchema, ObjectSchema};
///
/// let schema = ObjectSchema::new(vec![("name".into(), JsonSchema.string().required())]).to_schema();
///
/// assert_eq!(schema["additionalProperties"], false);
/// assert_eq!(schema["required"], serde_json::json!(["name"]));
/// ```
#[derive(Debug, Clone)]
pub struct ObjectSchema {
    properties: Properties,
    name: String,
    strict: bool,
}

impl ObjectSchema {
    /// The schema of an object with these properties, named `schema_definition`.
    pub fn new(properties: Properties) -> Self {
        Self {
            properties,
            name: "schema_definition".into(),
            strict: false,
        }
    }

    /// Names the schema.
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Marks the schema strict.
    #[must_use]
    pub const fn strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// The schema's name.
    pub fn schema_name(&self) -> &str {
        &self.name
    }

    /// Whether the schema is strict.
    pub const fn is_strict(&self) -> bool {
        self.strict
    }

    /// The schema as JSON.
    pub fn to_schema(&self) -> Value {
        let object = JsonSchema
            .object(self.properties.clone())
            .without_additional_properties();
        disable_additional_properties(object.to_value())
    }
}

fn is_object_type(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
        _ => false,
    }
}

/// Sets `additionalProperties: false` on every object of the schema.
fn disable_additional_properties(mut schema: Value) -> Value {
    let Value::Object(map) = &mut schema else {
        return schema;
    };

    if is_object_type(map) {
        map.insert("additionalProperties".into(), Value::Bool(false));
        if let Some(Value::Object(properties)) = map.get_mut("properties") {
            for property in properties.values_mut() {
                if property.is_object() {
                    *property = disable_additional_properties(property.take());
                }
            }
        }
    }

    if let Some(items) = map.get_mut("items").filter(|items| items.is_object()) {
        *items = disable_additional_properties(items.take());
    }

    if let Some(Value::Array(branches)) = map.get_mut("anyOf") {
        for branch in branches {
            if branch.is_object() {
                *branch = disable_additional_properties(branch.take());
            }
        }
    }

    schema
}

/// Fake data matching a JSON schema, for faked structured agents:
/// `generate_fake_data_for_json_schema_type`.
pub fn fake_data(schema: &Value) -> Value {
    let mut rng = rand::rng();

    if let Some(Value::Array(members)) = schema.get("enum")
        && !members.is_empty()
    {
        let member = members[rng.random_range(0..members.len())].clone();
        return if type_name(schema) == Some("array") {
            json!([member])
        } else {
            member
        };
    }
    if let Some(default) = schema.get("default") {
        return default.clone();
    }

    match type_name(schema) {
        Some("object") => {
            let mut result = Map::new();
            if let Some(Value::Object(properties)) = schema.get("properties") {
                for (key, property) in properties {
                    result.insert(key.clone(), fake_data(property));
                }
            }
            Value::Object(result)
        }
        Some("array") => {
            let min = schema.get("minItems").and_then(Value::as_u64).unwrap_or(1);
            let max = schema.get("maxItems").and_then(Value::as_u64).unwrap_or(min.max(3));
            let count = rng.random_range(min..=max.max(min));
            match schema.get("items") {
                Some(items) => Value::Array((0..count).map(|_| fake_data(items)).collect()),
                None => json!([]),
            }
        }
        Some("string") => match schema.get("format").and_then(Value::as_str) {
            Some("date") => json!(laravel::now().strftime("%Y-%m-%d").to_string()),
            Some("date-time") => json!(laravel::now().strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()),
            Some("email") => json!("user@example.com"),
            Some("time") => json!(laravel::now().strftime("%H:%M:%S").to_string()),
            Some("uri" | "url") => json!("https://example.com"),
            Some("uuid") => json!(laravel::str::uuid().to_string()),
            Some(_) => json!("string"),
            None => {
                let min = schema.get("minLength").and_then(Value::as_u64).unwrap_or(1);
                let max = schema.get("maxLength").and_then(Value::as_u64).unwrap_or(min.max(10));
                let length = rng.random_range(min..=max.max(min));
                json!(laravel::str::random(usize::try_from(length).unwrap_or(10)))
            }
        },
        Some("integer") => {
            let min = schema.get("minimum").and_then(Value::as_i64).unwrap_or(0);
            let max = schema.get("maximum").and_then(Value::as_i64).unwrap_or(min.max(100));
            json!(rng.random_range(min..=max.max(min)))
        }
        Some("number") => {
            let min = schema.get("minimum").and_then(Value::as_f64).unwrap_or(0.0);
            let max = schema.get("maximum").and_then(Value::as_f64).unwrap_or(min.max(100.0));
            json!(min + rng.random::<f64>() * (max - min))
        }
        Some("boolean") => json!(rng.random_bool(0.5)),
        _ => Value::Null,
    }
}

fn type_name(schema: &Value) -> Option<&str> {
    match schema.get("type")? {
        Value::String(kind) => Some(kind),
        Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).find(|kind| *kind != "null"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn object_schemas_disable_additional_properties_at_every_level() {
        let schema = ObjectSchema::new(vec![
            ("name".into(), JsonSchema.string().required()),
            (
                "address".into(),
                JsonSchema.object(vec![("city".into(), JsonSchema.string())]),
            ),
            (
                "tags".into(),
                JsonSchema
                    .array()
                    .items(JsonSchema.object(vec![("label".into(), JsonSchema.string())])),
            ),
        ])
        .to_schema();

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["address"]["additionalProperties"], false);
        assert_eq!(schema["properties"]["tags"]["items"]["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["name"]));
    }

    #[test]
    fn the_anthropic_sanitizer_moves_rejected_constraints_into_descriptions() {
        let schema = crate::gateway::anthropic::sanitize(json!({
            "type": "object",
            "properties": {
                "score": { "type": "integer", "minimum": 1, "maximum": 10, "description": "The score" },
                "name": { "type": ["string", "null"], "maxLength": 1 },
            },
            "additionalProperties": true,
        }));

        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["properties"]["score"],
            json!({ "type": "integer", "description": "The score. Must be at least 1. Must be at most 10." })
        );
        assert_eq!(
            schema["properties"]["name"]["anyOf"][0],
            json!({ "type": "string", "description": "Must be at most 1 character." })
        );
        assert_eq!(schema["properties"]["name"]["anyOf"][1], json!({ "type": "null" }));
    }

    #[test]
    fn fake_data_follows_the_schema() {
        let schema = ObjectSchema::new(vec![
            ("feedback".into(), JsonSchema.string().required()),
            ("score".into(), JsonSchema.integer().min(1).max(10).required()),
            ("mood".into(), JsonSchema.string().enum_values(["happy"])),
            ("ok".into(), JsonSchema.boolean().default(true)),
        ])
        .to_schema();

        let data = fake_data(&schema);

        assert!(data["feedback"].is_string());
        assert!((1..=10).contains(&data["score"].as_i64().unwrap()));
        assert_eq!(data["mood"], "happy");
        assert_eq!(data["ok"], true);
    }
}
