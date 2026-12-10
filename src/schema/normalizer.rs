//! Rewriting an arbitrary JSON Schema into what the schema builder supports:
//! `Laravel\Ai\Schema\SchemaNormalizer`.
//!
//! References are inlined, `allOf` merged, `anyOf` and `oneOf` collapsed, unsupported keywords
//! dropped, `const` turned into `enum`, and every node given a type. The builder has no `anyOf`
//! type, so `anyOf` collapses as PHP's does when `illuminate/json-schema` lacks `AnyOfType`.

use serde_json::{Map, Value};

use crate::error::AiError;

type Object = Map<String, Value>;

const TYPE_KEYWORDS: [&str; 14] = [
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minimum",
    "maximum",
    "multipleOf",
    "items",
    "minItems",
    "maxItems",
    "uniqueItems",
    "properties",
    "required",
    "additionalProperties",
];

const UNSUPPORTED: [&str; 24] = [
    "$schema",
    "$id",
    "$anchor",
    "$comment",
    "not",
    "if",
    "then",
    "else",
    "patternProperties",
    "dependentSchemas",
    "dependentRequired",
    "unevaluatedProperties",
    "contains",
    "minContains",
    "maxContains",
    "prefixItems",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "minProperties",
    "maxProperties",
    "exclusiveMinimum",
    "exclusiveMaximum",
];

const SCALAR_TYPES: [&str; 4] = ["string", "integer", "number", "boolean"];

const TYPES: [&str; 7] = ["string", "integer", "number", "boolean", "object", "array", "null"];

const MAX_NODES: usize = 10_000;

type Seen = Vec<String>;

/// `SchemaNormalizer::normalize($schema)`.
///
/// # Errors
///
/// Fails for a schema that expands to more than 10,000 nodes.
pub fn normalize(schema: &Object) -> laravel::Result<Object> {
    let mut normalizer = Normalizer { nodes: 0 };
    normalizer.node(schema.clone(), schema, Vec::new())
}

struct Normalizer {
    nodes: usize,
}

fn array_of(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(items)) => items.values().cloned().collect(),
        _ => Vec::new(),
    }
}

fn object_of(value: Option<&Value>) -> Option<Object> {
    match value {
        Some(Value::Object(object)) => Some(object.clone()),
        Some(Value::Array(items)) if items.is_empty() => Some(Map::new()),
        _ => None,
    }
}

/// PHP's `is_array()` for a schema member.
fn is_array(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Object(_) | Value::Array(_)))
}

fn unique(values: Vec<Value>) -> Vec<Value> {
    let mut unique: Vec<Value> = Vec::new();
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

/// `array_merge($base, $overlay)` for string keys.
fn merge(base: &Object, overlay: &Object) -> Object {
    let mut merged = base.clone();
    for (key, value) in overlay {
        merged.insert(key.clone(), value.clone());
    }
    merged
}

fn type_list(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(types)) => types.clone(),
        Some(other) => vec![other.clone()],
        None => vec![Value::Null],
    }
}

fn is_null_branch(schema: &Object) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "null",
        Some(Value::Array(kinds)) => kinds.len() == 1 && kinds[0] == "null",
        _ => false,
    }
}

fn is_object_branch(branch: &Object) -> bool {
    let non_null: Vec<Value> = type_list(branch.get("type"))
        .into_iter()
        .filter(|kind| kind != "null")
        .collect();
    non_null == [Value::String("object".into())]
}

impl Normalizer {
    fn node(&mut self, schema: Object, root: &Object, seen: Seen) -> laravel::Result<Object> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(AiError::InvalidArgument(format!("Schema expands to more than {MAX_NODES} nodes.")).into());
        }
        let (schema, seen) = inline_refs(schema, root, seen);
        let schema = merge_all_of(schema, root, seen.clone());
        let schema = self.collapse_unions(schema, root, &seen)?;
        let schema = collapse_multi_type(schema);
        let schema = normalize_keywords(schema);
        let schema = self.normalize_children(schema, root, &seen)?;
        Ok(ensure_type(schema))
    }

    fn collapse_unions(&mut self, mut schema: Object, root: &Object, seen: &Seen) -> laravel::Result<Object> {
        for key in ["anyOf", "oneOf"] {
            if !is_array(schema.get(key)) {
                continue;
            }
            let branches = array_of(schema.get(key));
            schema.remove(key);
            schema = self.merge_union(schema, branches, root, seen)?;
        }
        Ok(schema)
    }

    fn merge_union(
        &mut self,
        mut schema: Object,
        branches: Vec<Value>,
        root: &Object,
        seen: &Seen,
    ) -> laravel::Result<Object> {
        let mut nullable = false;
        let mut resolved: Vec<Object> = Vec::new();
        for branch in branches {
            let Some(branch) = object_of(Some(&branch)) else {
                continue;
            };
            let (branch, branch_seen) = inline_refs(branch, root, seen.clone());
            if branch.is_empty() {
                continue;
            }
            if is_null_branch(&branch) {
                nullable = true;
            } else {
                resolved.push(self.node(branch, root, branch_seen)?);
            }
        }
        if let Some(mut scalar_types) = scalar_union_types(&resolved) {
            if nullable {
                scalar_types.push(Value::String("null".into()));
            }
            schema.insert("type".into(), Value::Array(unique(scalar_types)));
            return Ok(schema);
        }
        if !resolved.is_empty() {
            schema = match merge_object_variants(&schema, &resolved) {
                Some(merged) => merged,
                None => {
                    let first = resolved
                        .iter()
                        .find(|branch| is_object_branch(branch))
                        .unwrap_or(&resolved[0])
                        .clone();
                    merge_schema(&schema, &first)
                }
            };
        }
        if !nullable {
            return Ok(schema);
        }
        let kind = schema
            .get("type")
            .cloned()
            .unwrap_or_else(|| Value::String(base_type(&schema)));
        let mut types = type_list(Some(&kind));
        types.push(Value::String("null".into()));
        schema.insert("type".into(), Value::Array(unique(types)));
        Ok(schema)
    }

    fn normalize_children(&mut self, mut schema: Object, root: &Object, seen: &Seen) -> laravel::Result<Object> {
        if let Some(definitions) = object_of(schema.get("properties")) {
            let mut properties = Map::new();
            for (key, definition) in definitions {
                if let Some(definition) = object_of(Some(&definition)) {
                    properties.insert(key, Value::Object(self.node(definition, root, seen.clone())?));
                }
            }
            if is_array(schema.get("required")) {
                let required: Vec<Value> = array_of(schema.get("required"))
                    .into_iter()
                    .filter(|name| name.as_str().is_some_and(|name| properties.contains_key(name)))
                    .collect();
                schema.insert("required".into(), Value::Array(required));
            }
            schema.insert("properties".into(), Value::Object(properties));
        }
        if schema.get("items").is_some_and(|items| !items.is_null()) {
            match schema.get("items") {
                Some(Value::Object(items)) => {
                    let items = self.node(items.clone(), root, seen.clone())?;
                    schema.insert("items".into(), Value::Object(items));
                }
                _ => {
                    schema.remove("items");
                }
            }
        }
        Ok(schema)
    }
}

fn inline_refs(mut schema: Object, root: &Object, mut seen: Seen) -> (Object, Seen) {
    while let Some(Value::String(reference)) = schema.get("$ref").cloned() {
        schema.remove("$ref");
        if seen.contains(&reference) {
            break;
        }
        let Some(resolved) = lookup_ref(&reference, root) else {
            break;
        };
        seen.push(reference);
        schema = merge(&resolved, &schema);
    }
    (schema, seen)
}

fn raw_url_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&segment[index + 1..index + 3], 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn lookup_ref(reference: &str, root: &Object) -> Option<Object> {
    let path = reference.strip_prefix("#/")?;
    let mut target = Value::Object(root.clone());
    for segment in path.split('/') {
        let segment = raw_url_decode(segment).replace("~1", "/").replace("~0", "~");
        target = match target {
            Value::Object(object) => object.get(&segment)?.clone(),
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?.clone(),
            _ => return None,
        };
    }
    object_of(Some(&target))
}

fn merge_all_of(mut schema: Object, root: &Object, mut seen: Seen) -> Object {
    while is_array(schema.get("allOf")) {
        let branches = array_of(schema.get("allOf"));
        schema.remove("allOf");
        let mut merged = Map::new();
        for branch in branches {
            if let Some(branch) = object_of(Some(&branch)) {
                let (branch, branch_seen) = inline_refs(branch, root, seen);
                seen = branch_seen;
                merged = merge_schema(&merged, &branch);
            }
        }
        schema = merge_schema(&merged, &schema);
    }
    schema
}

fn merge_schema(base: &Object, overlay: &Object) -> Object {
    let mut required = array_of(base.get("required"));
    required.extend(array_of(overlay.get("required")));
    let required = unique(required);
    let mut properties = object_of(base.get("properties")).unwrap_or_default();
    for (key, value) in object_of(overlay.get("properties")).unwrap_or_default() {
        let merged = match (
            properties.get(&key).and_then(|existing| object_of(Some(existing))),
            object_of(Some(&value)),
        ) {
            (Some(existing), Some(value)) => Value::Object(merge_schema(&existing, &value)),
            _ => value,
        };
        properties.insert(key, merged);
    }
    let mut merged = merge(base, overlay);
    if !required.is_empty() {
        merged.insert("required".into(), Value::Array(required));
    }
    if !properties.is_empty() {
        merged.insert("properties".into(), Value::Object(properties));
    }
    merged
}

fn merge_object_variants(schema: &Object, branches: &[Object]) -> Option<Object> {
    let objects: Vec<Object> = branches
        .iter()
        .filter(|branch| is_object_branch(branch))
        .cloned()
        .collect();
    if objects.len() < 2 {
        return None;
    }
    Some(reduce_object_group(&objects, schema))
}

fn reduce_object_group(variants: &[Object], outer: &Object) -> Object {
    let mut property_lists: Vec<(String, Vec<Value>)> = Vec::new();
    let mut required_sets: Vec<Vec<Value>> = Vec::new();
    let mut nullable = false;
    let mut description: Option<String> = None;
    let mut closed = true;
    for variant in variants {
        nullable = nullable || variant.get("type").is_some_and(Value::is_array);
        for (key, property) in object_of(variant.get("properties")).unwrap_or_default() {
            match property_lists.iter_mut().find(|(existing, _)| *existing == key) {
                Some((_, list)) => list.push(property),
                None => property_lists.push((key, vec![property])),
            }
        }
        if is_array(variant.get("required")) {
            required_sets.push(array_of(variant.get("required")));
        }
        if description.is_none()
            && let Some(Value::String(text)) = variant.get("description")
        {
            description = Some(text.clone());
        }
        closed = closed && variant.get("additionalProperties") == Some(&Value::Bool(false));
    }
    let mut properties = Map::new();
    for (key, list) in property_lists {
        properties.insert(key, Value::Object(merge_variant_values(&list)));
    }
    for (key, property) in object_of(outer.get("properties")).unwrap_or_default() {
        let merged = match (
            properties.get(&key).and_then(|existing| object_of(Some(existing))),
            object_of(Some(&property)),
        ) {
            (Some(existing), Some(_)) => Value::Object(merge_variant_values(&[Value::Object(existing), property])),
            _ => property,
        };
        properties.insert(key, merged);
    }
    let mut result = outer.clone();
    result.insert(
        "type".into(),
        if nullable {
            serde_json::json!(["object", "null"])
        } else {
            Value::String("object".into())
        },
    );
    if properties.is_empty() {
        result.remove("properties");
    } else {
        result.insert("properties".into(), Value::Object(properties));
    }
    let outer_required = array_of(outer.get("required"));
    let branch_required: Vec<Value> = if required_sets.len() >= 2 {
        required_sets[0]
            .iter()
            .filter(|name| required_sets[1..].iter().all(|set| set.contains(name)))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let mut required = outer_required;
    required.extend(branch_required);
    let required = unique(required);
    if required.is_empty() {
        result.remove("required");
    } else {
        result.insert("required".into(), Value::Array(required));
    }
    if let Some(description) = description
        && !result.contains_key("description")
    {
        result.insert("description".into(), Value::String(description));
    }
    if closed && !result.contains_key("additionalProperties") {
        result.insert("additionalProperties".into(), Value::Bool(false));
    }
    result
}

fn merge_variant_values(list: &[Value]) -> Object {
    let list: Vec<Object> = list.iter().filter_map(|value| object_of(Some(value))).collect();
    if list.len() <= 1 {
        return list.into_iter().next().unwrap_or_default();
    }
    let objects: Vec<Object> = list.iter().filter(|value| is_object_branch(value)).cloned().collect();
    if objects.len() >= 2 {
        return reduce_object_group(&objects, &Map::new());
    }
    if let Some(object) = objects.into_iter().next() {
        return object;
    }
    union_scalar_values(&list)
}

fn union_scalar_values(list: &[Object]) -> Object {
    let mut merged = Map::new();
    let mut types: Vec<Value> = Vec::new();
    let mut enums: Vec<Value> = Vec::new();
    for value in list {
        merged = merge(&merged, value);
        types.extend(type_list(value.get("type")));
        if is_array(value.get("enum")) {
            enums.extend(array_of(value.get("enum")));
        }
    }
    let types = unique(types.into_iter().filter(|kind| !kind.is_null()).collect());
    if !merged.contains_key("items") && !types.is_empty() {
        merged.insert(
            "type".into(),
            if types.len() == 1 {
                types[0].clone()
            } else {
                Value::Array(types)
            },
        );
    }
    if !enums.is_empty() {
        merged.insert("enum".into(), Value::Array(unique(enums)));
    }
    merged
}

fn scalar_union_types(branches: &[Object]) -> Option<Vec<Value>> {
    if branches.len() < 2 {
        return None;
    }
    let mut types = Vec::new();
    for branch in branches {
        for kind in type_list(branch.get("type")) {
            if !kind.as_str().is_some_and(|kind| SCALAR_TYPES.contains(&kind)) {
                return None;
            }
            types.push(kind);
        }
    }
    Some(types)
}

fn is_type(value: &Value) -> bool {
    value.as_str().is_some_and(|kind| TYPES.contains(&kind))
}

fn collapse_multi_type(mut schema: Object) -> Object {
    let Some(Value::Array(kinds)) = schema.get("type").cloned() else {
        if let Some(kind) = schema.get("type")
            && (kind == "null" || (!kind.is_null() && !is_type(kind)))
        {
            schema.remove("type");
        }
        return schema;
    };
    let valid: Vec<Value> = kinds.into_iter().filter(is_type).collect();
    let non_null: Vec<&Value> = valid.iter().filter(|kind| *kind != "null").collect();
    if non_null.is_empty() {
        schema.remove("type");
        return schema;
    }
    let several = non_null.len() > 1;
    schema.insert(
        "type".into(),
        if valid.len() == 1 {
            valid[0].clone()
        } else {
            Value::Array(valid.clone())
        },
    );
    if several {
        for keyword in TYPE_KEYWORDS {
            schema.remove(keyword);
        }
    }
    schema
}

fn normalize_keywords(mut schema: Object) -> Object {
    for keyword in UNSUPPORTED {
        schema.remove(keyword);
    }
    schema.remove("$defs");
    schema.remove("definitions");
    if let Some(constant) = schema.remove("const") {
        schema.insert("enum".into(), Value::Array(vec![constant]));
    }
    if schema.get("default").is_some_and(Value::is_null) {
        schema.remove("default");
    }
    if schema.get("type").is_none_or(Value::is_null) && schema.contains_key("additionalProperties") {
        schema.insert("type".into(), Value::String("object".into()));
    }
    if schema
        .get("additionalProperties")
        .is_some_and(|value| *value != Value::Bool(false))
    {
        schema.remove("additionalProperties");
    }
    schema
}

fn ensure_type(mut schema: Object) -> Object {
    if ["anyOf", "oneOf", "allOf"]
        .iter()
        .any(|key| schema.get(*key).is_some_and(|value| !value.is_null()))
    {
        return schema;
    }
    let non_null: Vec<Value> = type_list(schema.get("type"))
        .into_iter()
        .filter(|kind| kind != "null")
        .collect();
    if !non_null.is_empty() && non_null.iter().all(is_type) {
        return schema;
    }
    schema.remove("type");
    let kind = base_type(&schema);
    schema.insert("type".into(), Value::String(kind));
    schema
}

fn set(schema: &Object, key: &str) -> bool {
    schema.get(key).is_some_and(|value| !value.is_null())
}

fn base_type(schema: &Object) -> String {
    if set(schema, "properties") || set(schema, "required") || set(schema, "additionalProperties") {
        return "object".into();
    }
    if set(schema, "items") || set(schema, "minItems") || set(schema, "maxItems") || set(schema, "uniqueItems") {
        return "array".into();
    }
    if let Some(Value::Array(values)) = schema.get("enum") {
        return infer_enum_type(values);
    }
    if set(schema, "minimum") || set(schema, "maximum") || set(schema, "multipleOf") {
        return "number".into();
    }
    "string".into()
}

fn infer_enum_type(values: &[Value]) -> String {
    let mut resolved: Option<&str> = None;
    for value in values {
        let current = match value {
            Value::Bool(_) => "boolean",
            Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            _ => return "string".into(),
        };
        match resolved {
            None => resolved = Some(current),
            Some(previous) if previous == current => {}
            Some(previous) if ["integer", "number"].contains(&previous) && ["integer", "number"].contains(&current) => {
                resolved = Some("number");
            }
            Some(_) => return "string".into(),
        }
    }
    resolved.unwrap_or("string").into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn normalized(schema: Value) -> Value {
        Value::Object(normalize(schema.as_object().unwrap()).unwrap())
    }

    #[test]
    fn refs_are_inlined_and_definitions_dropped() {
        let schema = normalized(json!({
            "type": "object",
            "$defs": { "City": { "type": "string", "description": "A city." } },
            "properties": { "city": { "$ref": "#/$defs/City" } },
            "required": ["city", "missing"],
        }));

        assert_eq!(
            schema,
            json!({ "type": "object", "properties": { "city": { "type": "string", "description": "A city." } }, "required": ["city"] })
        );
    }

    #[test]
    fn all_of_merges_and_unions_collapse() {
        let schema = normalized(json!({
            "allOf": [
                { "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a"] },
                { "properties": { "b": { "anyOf": [{ "type": "integer" }, { "type": "string" }, { "type": "null" }] } } },
            ],
        }));

        assert_eq!(schema["properties"]["b"]["type"], json!(["integer", "string", "null"]));
        assert_eq!(schema["required"], json!(["a"]));
        assert_eq!(schema["type"], "object");
    }

    #[test]
    fn keywords_are_normalized() {
        let schema = normalized(json!({ "const": 3, "examples": [3], "default": null }));
        assert_eq!(schema, json!({ "enum": [3], "type": "integer" }));

        let open = normalized(json!({ "additionalProperties": true }));
        assert_eq!(open, json!({ "type": "object" }));

        let tuple = normalized(json!({ "type": "array", "items": [{ "type": "string" }] }));
        assert_eq!(tuple, json!({ "type": "array" }));
    }

    #[test]
    fn object_variants_merge_their_properties() {
        let schema = normalized(json!({
            "oneOf": [
                { "type": "object", "properties": { "id": { "type": "integer" }, "a": { "type": "string" } }, "required": ["id", "a"], "additionalProperties": false },
                { "type": "object", "properties": { "id": { "type": "integer" }, "b": { "type": "boolean" } }, "required": ["id"], "additionalProperties": false },
            ],
        }));

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["id"]));
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["properties"].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["id", "a", "b"]
        );
    }

    #[test]
    fn recursive_refs_stop() {
        let schema = normalized(
            json!({ "$defs": { "Node": { "type": "object", "properties": { "next": { "$ref": "#/$defs/Node" } } } }, "$ref": "#/$defs/Node" }),
        );

        // The second visit of a reference stays unresolved, so `next` is an untyped node: a string.
        assert_eq!(schema["properties"]["next"]["type"], "string");
    }
}
