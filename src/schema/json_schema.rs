//! A builder for JSON Schema documents, the Rust counterpart of `illuminate/json-schema`, which
//! tools and structured agents use to describe their input and output.

use serde_json::{Map, Value};

/// The properties of an object schema, by name, in the order they're added.
pub type Properties = Vec<(String, Type)>;

/// Builds JSON Schema types. Tools receive one in [`Tool::schema`](crate::tools::Tool::schema):
///
/// ```
/// use laravel_ai::schema::{JsonSchema, Properties};
///
/// fn schema(schema: &JsonSchema) -> Properties {
///     vec![
///         ("location".into(), schema.string().description("The city.").required()),
///         ("units".into(), schema.string().enum_values(["celsius", "fahrenheit"]).default("celsius")),
///     ]
/// }
///
/// let object = JsonSchema.object(schema(&JsonSchema)).to_value();
///
/// assert_eq!(object["required"], serde_json::json!(["location"]));
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct JsonSchema;

impl JsonSchema {
    /// An object with the given properties.
    #[must_use]
    pub fn object(&self, properties: impl IntoIterator<Item = (String, Type)>) -> Type {
        let mut object = Type::new(Kind::Object);
        object.properties = properties.into_iter().collect();
        object
    }

    /// An array.
    #[must_use]
    pub fn array(&self) -> Type {
        Type::new(Kind::Array)
    }

    /// A string.
    #[must_use]
    pub fn string(&self) -> Type {
        Type::new(Kind::String)
    }

    /// An integer.
    #[must_use]
    pub fn integer(&self) -> Type {
        Type::new(Kind::Integer)
    }

    /// A number.
    #[must_use]
    pub fn number(&self) -> Type {
        Type::new(Kind::Number)
    }

    /// A boolean.
    #[must_use]
    pub fn boolean(&self) -> Type {
        Type::new(Kind::Boolean)
    }

    /// A value of any of the given types, such as `["string", "integer", "null"]`. Including
    /// `null` makes the type nullable.
    ///
    /// # Panics
    ///
    /// Panics when a name isn't `string`, `integer`, `number`, `boolean`, `object`, `array`, or
    /// `null`.
    #[must_use]
    pub fn union<'a>(&self, types: impl IntoIterator<Item = &'a str>) -> Type {
        let mut union = Type::new(Kind::Union(Vec::new()));
        let mut names: Vec<String> = Vec::new();
        for name in types {
            if name == "null" {
                union.nullable = true;
                continue;
            }
            assert!(
                SUPPORTED_UNION.contains(&name),
                "Unsupported JSON Schema type [{name}] in a multi-type union."
            );
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_owned());
            }
        }
        union.kind = Kind::Union(names);
        union
    }
}

const SUPPORTED_UNION: [&str; 6] = ["string", "integer", "number", "boolean", "object", "array"];

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Array,
    Boolean,
    Integer,
    Number,
    Object,
    String,
    Union(Vec<String>),
}

/// A JSON Schema type, built with [`JsonSchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct Type {
    kind: Kind,
    required: bool,
    nullable: bool,
    title: Option<String>,
    description: Option<String>,
    default: Option<Value>,
    enumeration: Option<Vec<Value>>,
    // Strings...
    min_length: Option<u64>,
    max_length: Option<u64>,
    pattern: Option<String>,
    format: Option<String>,
    // Numbers...
    minimum: Option<Value>,
    maximum: Option<Value>,
    multiple_of: Option<Value>,
    // Arrays...
    min_items: Option<u64>,
    max_items: Option<u64>,
    items: Option<Box<Type>>,
    unique_items: bool,
    // Objects...
    additional_properties: Option<bool>,
    properties: Properties,
    // Other keywords...
    extra: Vec<(String, Value)>,
}

impl Type {
    const fn new(kind: Kind) -> Self {
        Self {
            kind,
            required: false,
            nullable: false,
            title: None,
            description: None,
            default: None,
            enumeration: None,
            min_length: None,
            max_length: None,
            pattern: None,
            format: None,
            minimum: None,
            maximum: None,
            multiple_of: None,
            min_items: None,
            max_items: None,
            items: None,
            unique_items: false,
            additional_properties: None,
            properties: Vec::new(),
            extra: Vec::new(),
        }
    }

    /// Mark the property as required in its object.
    #[must_use]
    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Let the value be `null` too.
    #[must_use]
    pub const fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    /// Give the type a title.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Describe the type.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// The value to use when the value is missing.
    #[must_use]
    pub fn default(mut self, value: impl Into<Value>) -> Self {
        let value = value.into();
        self.default = (!value.is_null()).then_some(value);
        self
    }

    /// Allow only these values, in this order.
    #[must_use]
    pub fn enum_values<V: Into<Value>>(mut self, values: impl IntoIterator<Item = V>) -> Self {
        self.enumeration = Some(values.into_iter().map(Into::into).collect());
        self
    }

    /// The minimum: the length of a string, the value of a number, or the items of an array.
    #[must_use]
    pub fn min(mut self, value: impl Into<Value>) -> Self {
        let value = value.into();
        match self.kind {
            Kind::String => self.min_length = value.as_u64(),
            Kind::Array => self.min_items = value.as_u64(),
            _ => self.minimum = Some(value),
        }
        self
    }

    /// The maximum: the length of a string, the value of a number, or the items of an array.
    #[must_use]
    pub fn max(mut self, value: impl Into<Value>) -> Self {
        let value = value.into();
        match self.kind {
            Kind::String => self.max_length = value.as_u64(),
            Kind::Array => self.max_items = value.as_u64(),
            _ => self.maximum = Some(value),
        }
        self
    }

    /// A regular expression a string must match.
    #[must_use]
    pub fn pattern(mut self, pattern: impl Into<String>) -> Self {
        self.pattern = Some(pattern.into());
        self
    }

    /// A string's format, such as `date-time` or `email`.
    #[must_use]
    pub fn format(mut self, format: impl Into<String>) -> Self {
        self.format = Some(format.into());
        self
    }

    /// A number the value must be a multiple of.
    #[must_use]
    pub fn multiple_of(mut self, value: impl Into<Value>) -> Self {
        self.multiple_of = Some(value.into());
        self
    }

    /// The type of an array's items.
    #[must_use]
    pub fn items(mut self, items: Self) -> Self {
        self.items = Some(Box::new(items));
        self
    }

    /// Require an array's items to be unique.
    #[must_use]
    pub const fn unique(mut self) -> Self {
        self.unique_items = true;
        self
    }

    /// Reject properties an object doesn't declare.
    #[must_use]
    pub const fn without_additional_properties(mut self) -> Self {
        self.additional_properties = Some(false);
        self
    }

    /// Add any other keyword to the schema, such as `examples`.
    #[must_use]
    pub fn keyword(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.extra.push((key.into(), value.into()));
        self
    }

    /// Whether the property is required.
    #[must_use]
    pub const fn is_required(&self) -> bool {
        self.required
    }

    /// The object's properties.
    #[must_use]
    pub fn properties(&self) -> &Properties {
        &self.properties
    }

    /// A type from a JSON Schema object: `JsonSchema::fromArray()`. `None` when its `type` is
    /// missing or unsupported.
    #[must_use]
    pub fn from_value(schema: &Value) -> Option<Self> {
        let schema = schema.as_object()?;
        let names: Vec<&str> = match schema.get("type")? {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().map(Value::as_str).collect::<Option<_>>()?,
            _ => return None,
        };
        let nullable = names.contains(&"null");
        let names: Vec<&str> = names.into_iter().filter(|name| *name != "null").collect();
        let kind = match names.as_slice() {
            ["array"] => Kind::Array,
            ["boolean"] => Kind::Boolean,
            ["integer"] => Kind::Integer,
            ["number"] => Kind::Number,
            ["object"] => Kind::Object,
            ["string"] => Kind::String,
            [] => return None,
            several if several.iter().all(|name| SUPPORTED_UNION.contains(name)) && several.len() > 1 => {
                Kind::Union(several.iter().map(|name| (*name).to_owned()).collect())
            }
            _ => return None,
        };
        let mut result = Self::new(kind);
        result.nullable = nullable;
        let string = |key: &str| schema.get(key).and_then(Value::as_str).map(str::to_owned);
        let count = |key: &str| schema.get(key).and_then(Value::as_u64);
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        for (key, value) in schema {
            match key.as_str() {
                "type" | "required" => {}
                "title" => result.title = string("title"),
                "description" => result.description = string("description"),
                "default" => result.default = Some(value.clone()),
                "enum" => result.enumeration = value.as_array().cloned(),
                "minLength" => result.min_length = count("minLength"),
                "maxLength" => result.max_length = count("maxLength"),
                "pattern" => result.pattern = string("pattern"),
                "format" => result.format = string("format"),
                "minimum" => result.minimum = Some(value.clone()),
                "maximum" => result.maximum = Some(value.clone()),
                "multipleOf" => result.multiple_of = Some(value.clone()),
                "minItems" => result.min_items = count("minItems"),
                "maxItems" => result.max_items = count("maxItems"),
                "items" => result.items = Self::from_value(value).map(Box::new),
                "uniqueItems" => result.unique_items = value.as_bool() == Some(true),
                "additionalProperties" => result.additional_properties = value.as_bool(),
                "properties" => {
                    for (name, property) in value.as_object()? {
                        let mut property = Self::from_value(property)?;
                        property.required = required.contains(&name.as_str());
                        result.properties.push((name.clone(), property));
                    }
                }
                _ => result.extra.push((key.clone(), value.clone())),
            }
        }
        Some(result)
    }

    /// The schema as JSON, in the order `illuminate/json-schema` writes its members.
    #[must_use]
    pub fn to_value(&self) -> Value {
        Value::Object(self.to_object())
    }

    /// The schema as a JSON object.
    #[must_use]
    pub fn to_object(&self) -> Map<String, Value> {
        let mut schema = Map::new();
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                schema.insert(key.to_owned(), value);
            }
        };

        put("title", self.title.clone().map(Value::String));
        put("description", self.description.clone().map(Value::String));
        put("default", self.default.clone());
        put("enum", self.enumeration.clone().map(Value::Array));

        match &self.kind {
            Kind::String => {
                put("minLength", self.min_length.map(Value::from));
                put("maxLength", self.max_length.map(Value::from));
                put("pattern", self.pattern.clone().map(Value::String));
                put("format", self.format.clone().map(Value::String));
            }
            Kind::Integer | Kind::Number => {
                put("minimum", self.minimum.clone());
                put("maximum", self.maximum.clone());
                put("multipleOf", self.multiple_of.clone());
            }
            Kind::Array => {
                put("minItems", self.min_items.map(Value::from));
                put("maxItems", self.max_items.map(Value::from));
                put("items", self.items.as_ref().map(|items| items.to_value()));
                put("uniqueItems", self.unique_items.then_some(Value::Bool(true)));
            }
            Kind::Object => {
                put("additionalProperties", self.additional_properties.map(Value::Bool));
                if !self.properties.is_empty() {
                    let properties = self
                        .properties
                        .iter()
                        .map(|(name, property)| (name.clone(), property.to_value()))
                        .collect();
                    put("properties", Some(Value::Object(properties)));
                }
            }
            Kind::Boolean | Kind::Union(_) => {}
        }

        let names: Vec<Value> = match &self.kind {
            Kind::Array => vec!["array".into()],
            Kind::Boolean => vec!["boolean".into()],
            Kind::Integer => vec!["integer".into()],
            Kind::Number => vec!["number".into()],
            Kind::Object => vec!["object".into()],
            Kind::String => vec!["string".into()],
            Kind::Union(names) => names.iter().cloned().map(Value::String).collect(),
        };
        let single = !matches!(self.kind, Kind::Union(_));
        let kind = match (single, self.nullable) {
            (true, false) => names[0].clone(),
            (_, true) => Value::Array(names.into_iter().chain([Value::from("null")]).collect()),
            (false, false) => Value::Array(names),
        };
        put("type", Some(kind));

        if matches!(self.kind, Kind::Object) {
            let required: Vec<Value> = self
                .properties
                .iter()
                .filter(|(_, property)| property.required)
                .map(|(name, _)| Value::String(name.clone()))
                .collect();
            if !self.properties.is_empty() && !required.is_empty() {
                put("required", Some(Value::Array(required)));
            }
        }

        for (key, value) in &self.extra {
            schema.insert(key.clone(), value.clone());
        }

        schema
    }
}
