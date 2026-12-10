//! Tools the provider runs itself: `WebSearch`, `WebFetch`, `CodeExecution`, `FileSearch` and
//! `ToolSearch`, mapped for OpenAI, Anthropic and Gemini.

use serde_json::{Map, Value, json};

use crate::error::AiError;
use crate::lab::Provider;
use crate::tools::Tools;

/// A tool the provider runs: `ProviderTool`.
#[derive(Debug, Clone)]
pub enum ProviderTool {
    /// `WebSearch`.
    WebSearch(WebSearch),
    /// `WebFetch`.
    WebFetch(WebFetch),
    /// `CodeExecution`.
    CodeExecution(CodeExecution),
    /// `FileSearch`.
    FileSearch(FileSearch),
    /// `ToolSearch`.
    ToolSearch(ToolSearch),
}

impl ProviderTool {
    fn class(&self) -> &'static str {
        match self {
            Self::WebSearch(_) => "WebSearch",
            Self::WebFetch(_) => "WebFetch",
            Self::CodeExecution(_) => "CodeExecution",
            Self::FileSearch(_) => "FileSearch",
            Self::ToolSearch(_) => "ToolSearch",
        }
    }

    fn provider_options(&self) -> &Map<String, Value> {
        match self {
            Self::WebSearch(tool) => &tool.provider_options,
            Self::WebFetch(tool) => &tool.provider_options,
            Self::CodeExecution(tool) => &tool.provider_options,
            Self::FileSearch(tool) => &tool.provider_options,
            Self::ToolSearch(tool) => &tool.provider_options,
        }
    }
}

macro_rules! into_provider_tool {
    ($($type:ident),*) => {
        $(impl From<$type> for ProviderTool {
            fn from(tool: $type) -> Self {
                Self::$type(tool)
            }
        })*
    };
}

into_provider_tool!(WebSearch, WebFetch, CodeExecution, FileSearch, ToolSearch);

/// Searches the web: `WebSearch`.
#[derive(Debug, Clone, Default)]
pub struct WebSearch {
    /// The most searches: `max()`.
    pub max_searches: Option<u32>,
    /// The only domains searched: `allow()`.
    pub allowed_domains: Vec<String>,
    /// The user's city.
    pub city: Option<String>,
    /// The user's region.
    pub region: Option<String>,
    /// The user's country.
    pub country: Option<String>,
    /// Options merged into the tool: `withProviderOptions()`.
    pub provider_options: Map<String, Value>,
}

impl WebSearch {
    /// A web search.
    pub fn new() -> Self {
        Self::default()
    }

    /// `max()`.
    #[must_use]
    pub fn max(mut self, max: u32) -> Self {
        self.max_searches = Some(max);
        self
    }

    /// `allow()`.
    #[must_use]
    pub fn allow<S: Into<String>>(mut self, domains: impl IntoIterator<Item = S>) -> Self {
        self.allowed_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// `location()`.
    #[must_use]
    pub fn location(mut self, city: Option<&str>, region: Option<&str>, country: Option<&str>) -> Self {
        self.city = city.map(str::to_owned);
        self.region = region.map(str::to_owned);
        self.country = country.map(str::to_owned);
        self
    }

    /// `hasLocation()`.
    pub fn has_location(&self) -> bool {
        self.city.is_some() || self.region.is_some() || self.country.is_some()
    }

    /// `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        self.provider_options = options;
        self
    }

    fn location_value(&self) -> Option<Value> {
        self.has_location().then(|| {
            let mut location = Map::new();
            location.insert("type".into(), json!("approximate"));
            for (key, value) in [
                ("city", &self.city),
                ("region", &self.region),
                ("country", &self.country),
            ] {
                if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                    location.insert(key.into(), json!(value));
                }
            }
            Value::Object(location)
        })
    }
}

/// Fetches web pages: `WebFetch`.
#[derive(Debug, Clone, Default)]
pub struct WebFetch {
    /// The most fetches: `max()`.
    pub max_searches: Option<u32>,
    /// The only domains fetched: `allow()`.
    pub allowed_domains: Vec<String>,
    /// Options merged into the tool.
    pub provider_options: Map<String, Value>,
}

impl WebFetch {
    /// A web fetch.
    pub fn new() -> Self {
        Self::default()
    }

    /// `max()`.
    #[must_use]
    pub fn max(mut self, max: u32) -> Self {
        self.max_searches = Some(max);
        self
    }

    /// `allow()`.
    #[must_use]
    pub fn allow<S: Into<String>>(mut self, domains: impl IntoIterator<Item = S>) -> Self {
        self.allowed_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        self.provider_options = options;
        self
    }
}

/// Runs code in the provider's sandbox: `CodeExecution`.
#[derive(Debug, Clone, Default)]
pub struct CodeExecution {
    /// Options merged into the tool.
    pub provider_options: Map<String, Value>,
}

impl CodeExecution {
    /// Code execution.
    pub fn new() -> Self {
        Self::default()
    }

    /// `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        self.provider_options = options;
        self
    }
}

/// Searches vector stores: `FileSearch`.
#[derive(Debug, Clone, Default)]
pub struct FileSearch {
    /// The stores' IDs.
    pub stores: Vec<String>,
    /// The metadata filters.
    pub filters: Vec<Value>,
    /// Options merged into the tool.
    pub provider_options: Map<String, Value>,
}

impl FileSearch {
    /// A search of these stores (IDs or [`Store`](crate::Store)s).
    pub fn new<S: Into<String>>(stores: impl IntoIterator<Item = S>) -> Self {
        Self {
            stores: stores.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Only documents whose metadata equals the values: `new FileSearch($stores, [...])`.
    #[must_use]
    pub fn where_equals(mut self, filters: Map<String, Value>) -> Self {
        self.filters = filters
            .into_iter()
            .map(|(key, value)| json!({ "type": "eq", "key": key, "value": value }))
            .collect();
        self
    }

    /// Filters built with a [`FileSearchQuery`]: `new FileSearch($stores, fn ($query) => ...)`.
    #[must_use]
    pub fn where_using(mut self, build: impl FnOnce(&mut FileSearchQuery)) -> Self {
        let mut query = FileSearchQuery::default();
        build(&mut query);
        self.filters = query.filters;
        self
    }

    /// `ids()`.
    pub fn ids(&self) -> &[String] {
        &self.stores
    }

    /// `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        self.provider_options = options;
        self
    }
}

/// Metadata filters of a [`FileSearch`]: `FileSearchQuery`.
#[derive(Debug, Clone, Default)]
pub struct FileSearchQuery {
    filters: Vec<Value>,
}

impl FileSearchQuery {
    /// `where()`.
    pub fn where_(&mut self, key: &str, value: impl Into<Value>) -> &mut Self {
        self.filters
            .push(json!({ "type": "eq", "key": key, "value": value.into() }));
        self
    }

    /// `whereNot()`.
    pub fn where_not(&mut self, key: &str, value: impl Into<Value>) -> &mut Self {
        self.filters
            .push(json!({ "type": "ne", "key": key, "value": value.into() }));
        self
    }

    /// `whereIn()`.
    pub fn where_in<V: Into<Value>>(&mut self, key: &str, values: impl IntoIterator<Item = V>) -> &mut Self {
        let values: Vec<Value> = values.into_iter().map(Into::into).collect();
        self.filters.push(json!({ "type": "in", "key": key, "value": values }));
        self
    }

    /// `whereNotIn()`.
    pub fn where_not_in<V: Into<Value>>(&mut self, key: &str, values: impl IntoIterator<Item = V>) -> &mut Self {
        let values: Vec<Value> = values.into_iter().map(Into::into).collect();
        self.filters.push(json!({ "type": "nin", "key": key, "value": values }));
        self
    }

    /// `toArray()`.
    pub fn to_array(&self) -> Vec<Value> {
        self.filters.clone()
    }
}

/// Lets the model search the tools it's given and load them when needed: `ToolSearch`.
#[derive(Debug, Clone, Default)]
pub struct ToolSearch {
    /// The deferred tools.
    pub tools: Tools,
    /// `regex` or `bm25`, for Anthropic.
    pub strategy: Option<String>,
    /// Options merged into the tool.
    pub provider_options: Map<String, Value>,
}

impl ToolSearch {
    /// A search over these tools, with an optional strategy.
    ///
    /// # Errors
    ///
    /// Fails for a strategy other than `regex` or `bm25`.
    pub fn new(tools: Tools, strategy: Option<&str>) -> laravel::Result<Self> {
        if let Some(strategy) = strategy
            && !matches!(strategy, "regex" | "bm25")
        {
            return Err(AiError::InvalidArgument(format!(
                "Invalid tool search strategy [{strategy}]. Supported strategies: regex, bm25."
            ))
            .into());
        }
        Ok(Self {
            tools,
            strategy: strategy.map(str::to_owned),
            provider_options: Map::new(),
        })
    }

    /// `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        self.provider_options = options;
        self
    }
}

/// `toolsSupportedBy()`: drops the provider tools the provider doesn't support, and turns an
/// unsupported [`ToolSearch`] into the tools it defers.
pub(crate) fn supported_by(provider: &Provider, mut tools: Tools) -> Tools {
    let driver = provider.driver();
    let supports = |tool: &ProviderTool| match tool {
        ProviderTool::CodeExecution(_) => {
            matches!(driver, "groq" | "anthropic" | "gemini" | "azure" | "openai" | "xai")
        }
        ProviderTool::FileSearch(_) => matches!(driver, "xai" | "openai" | "azure" | "gemini"),
        ProviderTool::ToolSearch(_) => matches!(driver, "azure" | "anthropic" | "openai"),
        ProviderTool::WebFetch(_) => matches!(driver, "anthropic" | "openrouter" | "gemini"),
        ProviderTool::WebSearch(_) => {
            matches!(
                driver,
                "groq" | "gemini" | "anthropic" | "azure" | "openai" | "openrouter" | "xai"
            )
        }
    };
    let provider_tools = std::mem::take(&mut tools.provider_tools);
    for tool in provider_tools {
        if supports(&tool) {
            tools.provider_tools.push(tool);
        } else if let ProviderTool::ToolSearch(search) = tool {
            tools.tools.extend(search.tools.tools);
        }
    }
    tools
}

fn unsupported(provider: &Provider, what: &str) -> laravel::Error {
    AiError::Unsupported(format!("Provider [{}] does not support {what}.", provider.name())).into()
}

fn put_some(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        map.insert(key.into(), value);
    }
}

/// `$options + $defaults`: the left side wins.
fn plus(mut left: Map<String, Value>, right: Map<String, Value>) -> Map<String, Value> {
    for (key, value) in right {
        left.entry(key).or_insert(value);
    }
    left
}

/// `GeminiProvider::formatMetadataFilter()`.
fn gemini_filter(filters: &[Value]) -> laravel::Result<String> {
    let format = |value: &Value| match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) if text.parse::<f64>().is_ok() => text.clone(),
        other => {
            let text = match other {
                Value::String(text) => text.clone(),
                Value::Bool(true) => "1".into(),
                Value::Bool(false) | Value::Null => String::new(),
                other => other.to_string(),
            };
            format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
        }
    };
    let mut parts = Vec::new();
    for filter in filters {
        let key = filter["key"].as_str().unwrap_or_default();
        let valid = key
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        if !valid {
            return Err(AiError::InvalidArgument(format!("Invalid metadata filter key [{key}].")).into());
        }
        let values = || filter["value"].as_array().cloned().unwrap_or_default();
        let inner = match filter["type"].as_str().unwrap_or_default() {
            "eq" => format!("{key}={}", format(&filter["value"])),
            "ne" => format!("{key}!={}", format(&filter["value"])),
            "in" => values()
                .iter()
                .map(|value| format!("{key}={}", format(value)))
                .collect::<Vec<_>>()
                .join(" OR "),
            _ => values()
                .iter()
                .map(|value| format!("{key}!={}", format(value)))
                .collect::<Vec<_>>()
                .join(" AND "),
        };
        parts.push(format!("({inner})"));
    }
    Ok(parts.join(" AND "))
}

/// The provider tools as the provider's API declares them: the gateways' `mapProviderTool()`.
///
/// # Errors
///
/// Fails for a tool the provider doesn't run.
pub(crate) fn definitions(provider: &Provider, tools: &Tools) -> laravel::Result<Vec<Value>> {
    let driver = provider.driver();
    let mut mapped = Vec::new();
    for tool in &tools.provider_tools {
        let options = tool.provider_options().clone();
        // Azure maps its tools as OpenAI does, without file search filters.
        let driver = if driver == "azure" {
            if let ProviderTool::FileSearch(search) = tool
                && !search.filters.is_empty()
            {
                return Err(AiError::InvalidArgument(
                    "Azure OpenAI does not support file search metadata filters.".into(),
                )
                .into());
            }
            "openai"
        } else {
            driver
        };
        let value = match (driver, tool) {
            ("xai", ProviderTool::CodeExecution(_)) => {
                let mut definition = Map::new();
                definition.insert("type".into(), json!("code_interpreter"));
                definition.extend(options);
                Value::Object(definition)
            }
            ("xai", ProviderTool::FileSearch(search)) => {
                if !search.filters.is_empty() {
                    return Err(
                        AiError::InvalidArgument("xAI does not support file search metadata filters.".into()).into(),
                    );
                }
                let mut defaults = Map::new();
                if !search.stores.is_empty() {
                    defaults.insert("vector_store_ids".into(), json!(search.stores));
                }
                let mut definition = Map::new();
                definition.insert("type".into(), json!("file_search"));
                definition.extend(plus(defaults, options));
                Value::Object(definition)
            }
            ("xai", ProviderTool::WebSearch(search)) => {
                let mut defaults = Map::new();
                if !search.allowed_domains.is_empty() {
                    defaults.insert("allowed_domains".into(), json!(search.allowed_domains));
                }
                let mut definition = Map::new();
                definition.insert("type".into(), json!("web_search"));
                definition.extend(plus(defaults, options));
                Value::Object(definition)
            }
            ("xai", ProviderTool::ToolSearch(_)) => return Err(unsupported(provider, "the [ToolSearch] tool")),
            // `GroqGateway::mapCodeExecutionTool()` and `mapWebSearchTool()`.
            ("groq", ProviderTool::CodeExecution(_) | ProviderTool::WebSearch(_)) => {
                let kind = if matches!(tool, ProviderTool::CodeExecution(_)) {
                    "code_interpreter"
                } else {
                    "browser_search"
                };
                let mut definition = Map::new();
                definition.insert("type".into(), json!(kind));
                definition.extend(options);
                Value::Object(definition)
            }
            // `OpenRouterGateway::mapWebFetchTool()` and `mapWebSearchTool()`, with
            // `OpenRouterProvider::serverToolOptions()`.
            ("openrouter", ProviderTool::WebFetch(_) | ProviderTool::WebSearch(_)) => {
                let (kind, max, domains, location) = match tool {
                    ProviderTool::WebFetch(fetch) => {
                        ("openrouter:web_fetch", fetch.max_searches, &fetch.allowed_domains, None)
                    }
                    ProviderTool::WebSearch(search) => (
                        "openrouter:web_search",
                        search.max_searches,
                        &search.allowed_domains,
                        search.location_value(),
                    ),
                    _ => unreachable!("matched above"),
                };
                let mut parameters = Map::new();
                put_some(
                    &mut parameters,
                    "max_uses",
                    max.filter(|max| *max > 0).map(|max| json!(max)),
                );
                put_some(
                    &mut parameters,
                    "allowed_domains",
                    (!domains.is_empty()).then(|| json!(domains)),
                );
                put_some(&mut parameters, "user_location", location);
                let parameters = plus(parameters, options);
                let mut definition = Map::new();
                definition.insert("type".into(), json!(kind));
                if !parameters.is_empty() {
                    definition.insert("parameters".into(), Value::Object(parameters));
                }
                Value::Object(definition)
            }
            (_, ProviderTool::ToolSearch(search)) => {
                if search.tools.is_empty() {
                    continue;
                }
                match driver {
                    "openai" => {
                        if provider.config().get("store").and_then(Value::as_bool) == Some(false) {
                            return Err(AiError::Unsupported(format!(
                                "Provider [{}] does not support tool search when response storage is disabled (store=false).",
                                provider.name()
                            ))
                            .into());
                        }
                        let mut definition = Map::new();
                        definition.insert("type".into(), json!("tool_search"));
                        for (key, value) in options {
                            if key != "type" {
                                definition.insert(key, value);
                            }
                        }
                        Value::Object(definition)
                    }
                    "anthropic" => {
                        let strategy = if search.strategy.as_deref() == Some("bm25") {
                            "bm25"
                        } else {
                            "regex"
                        };
                        let mut definition = Map::new();
                        definition.insert("type".into(), json!(format!("tool_search_tool_{strategy}_20251119")));
                        definition.insert("name".into(), json!(format!("tool_search_tool_{strategy}")));
                        for (key, value) in options {
                            if !matches!(key.as_str(), "strategy" | "type" | "name") {
                                definition.insert(key, value);
                            }
                        }
                        Value::Object(definition)
                    }
                    _ => return Err(unsupported(provider, "the [ToolSearch] tool")),
                }
            }
            ("openai", ProviderTool::CodeExecution(_)) => {
                let mut definition = Map::new();
                definition.insert("type".into(), json!("code_interpreter"));
                definition.extend(plus(
                    options,
                    [("container".to_owned(), json!({ "type": "auto" }))]
                        .into_iter()
                        .collect(),
                ));
                Value::Object(definition)
            }
            ("openai", ProviderTool::FileSearch(search)) => {
                let mut definition = Map::new();
                definition.insert("type".into(), json!("file_search"));
                if !search.stores.is_empty() {
                    definition.insert("vector_store_ids".into(), json!(search.stores));
                }
                if !search.filters.is_empty() {
                    definition.insert("filters".into(), json!({ "type": "and", "filters": search.filters }));
                }
                Value::Object(definition)
            }
            ("openai", ProviderTool::WebSearch(search)) => {
                let mut options = options;
                let mut filters = Map::new();
                if !search.allowed_domains.is_empty() {
                    filters.insert("allowed_domains".into(), json!(search.allowed_domains));
                }
                if let Some(Value::Object(given)) = options.remove("filters") {
                    filters.extend(given);
                }
                let mut defaults = Map::new();
                put_some(
                    &mut defaults,
                    "filters",
                    (!filters.is_empty()).then_some(Value::Object(filters)),
                );
                put_some(&mut defaults, "user_location", search.location_value());
                let mut definition = Map::new();
                definition.insert("type".into(), json!("web_search"));
                definition.extend(plus(defaults, options));
                Value::Object(definition)
            }
            ("anthropic", ProviderTool::CodeExecution(_)) => {
                let mut definition = Map::new();
                definition.insert("type".into(), json!("code_execution_20260120"));
                definition.insert("name".into(), json!("code_execution"));
                definition.extend(options);
                Value::Object(definition)
            }
            ("anthropic", ProviderTool::WebFetch(fetch)) => {
                let mut defaults = Map::new();
                put_some(&mut defaults, "max_uses", fetch.max_searches.map(|max| json!(max)));
                put_some(
                    &mut defaults,
                    "allowed_domains",
                    (!fetch.allowed_domains.is_empty()).then(|| json!(fetch.allowed_domains)),
                );
                let mut definition = Map::new();
                definition.insert("type".into(), json!("web_fetch_20250910"));
                definition.insert("name".into(), json!("web_fetch"));
                definition.extend(plus(defaults, options));
                Value::Object(definition)
            }
            ("anthropic", ProviderTool::WebSearch(search)) => {
                let mut defaults = Map::new();
                put_some(&mut defaults, "max_uses", search.max_searches.map(|max| json!(max)));
                put_some(
                    &mut defaults,
                    "allowed_domains",
                    (!search.allowed_domains.is_empty()).then(|| json!(search.allowed_domains)),
                );
                put_some(&mut defaults, "user_location", search.location_value());
                let mut definition = Map::new();
                definition.insert("type".into(), json!("web_search_20250305"));
                definition.insert("name".into(), json!("web_search"));
                definition.extend(plus(defaults, options));
                Value::Object(definition)
            }
            ("gemini", ProviderTool::CodeExecution(_)) => {
                let mut definition = Map::new();
                definition.insert("type".into(), json!("code_execution"));
                definition.extend(options);
                Value::Object(definition)
            }
            ("gemini", ProviderTool::FileSearch(search)) => {
                let mut definition = Map::new();
                definition.insert("type".into(), json!("file_search"));
                if !search.stores.is_empty() {
                    definition.insert("file_search_store_names".into(), json!(search.stores));
                }
                if !search.filters.is_empty() {
                    definition.insert("metadata_filter".into(), json!(gemini_filter(&search.filters)?));
                }
                Value::Object(definition)
            }
            ("gemini", ProviderTool::WebFetch(_)) => json!({ "type": "url_context" }),
            ("gemini", ProviderTool::WebSearch(_)) => json!({ "type": "google_search" }),
            (_, other) => {
                let what = match other {
                    ProviderTool::CodeExecution(_) => "code execution".to_owned(),
                    ProviderTool::FileSearch(_) => "file search".to_owned(),
                    ProviderTool::WebFetch(_) => "web fetch".to_owned(),
                    ProviderTool::WebSearch(_) => "web search".to_owned(),
                    tool => format!("the [{}] tool", tool.class()),
                };
                return Err(unsupported(provider, &what));
            }
        };
        mapped.push(value);
    }
    Ok(mapped)
}

/// `ToolSearch::budget()`: each tool counts once, a tool search as its tools.
pub(crate) fn budget(tools: &Tools) -> usize {
    tools.len()
        + tools
            .provider_tools
            .iter()
            .map(|tool| match tool {
                ProviderTool::ToolSearch(search) => search.tools.len(),
                _ => 1,
            })
            .sum::<usize>()
}
