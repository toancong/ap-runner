//! The package's own tools: `AgentTool`, `SimilaritySearch` and the `FileStorage` tools, plus
//! the collection `rerank` macro as [`rerank_items`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::TryStreamExt;
use serde_json::{Value, json};

use crate::agent::Agent;
use crate::lab::Providers;
use crate::schema::{JsonSchema, Properties};
use crate::tools::{Request, Tool, Tools};

// ---------------------------------------------------------------------------------------------
// AgentTool
// ---------------------------------------------------------------------------------------------

/// An agent offered to another agent as a tool: `AgentTool`. The model passes a `task`, and
/// the sub-agent's answer is the result.
pub struct AgentTool<A: Agent> {
    agent: A,
}

impl<A: Agent> AgentTool<A> {
    /// The agent as a tool.
    pub fn new(agent: A) -> Self {
        Self { agent }
    }

    /// The agent: `agent()`.
    pub fn agent(&self) -> &A {
        &self.agent
    }
}

impl<A: Agent> Tool for AgentTool<A> {
    fn name(&self) -> String {
        self.agent.tool_name().unwrap_or_else(|| {
            crate::agent::agent_name::<A>()
                .rsplit("::")
                .next()
                .unwrap_or_default()
                .to_owned()
        })
    }

    fn description(&self) -> String {
        self.agent.tool_description().unwrap_or_else(|| {
            format!(
                "Delegates a task to the {} sub-agent and returns its response. Pass a clear, self-contained task description as the sub-agent runs in isolation and has no access to the parent conversation history.",
                self.name()
            )
        })
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let task = match request.get("task") {
            Some(Value::String(task)) => task.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        Ok(self.agent.prompt(task).await?.text)
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![(
            "task".into(),
            schema
                .string()
                .description("The task to delegate to this agent.")
                .required(),
        )]
    }
}

impl Tools {
    /// Adds an agent as a tool, as PHP turns agents in `tools()` into an `AgentTool`.
    pub fn add_agent<A: Agent>(&mut self, agent: A) -> &mut Self {
        self.add(AgentTool::new(agent))
    }
}

// ---------------------------------------------------------------------------------------------
// Reranking a collection
// ---------------------------------------------------------------------------------------------

/// What [`rerank_items`] reranks items by: one field, several fields as JSON, or a function.
pub enum RerankBy<T> {
    /// One field of each item.
    Field(String),
    /// Several fields, as a JSON object.
    Fields(Vec<String>),
    /// A function of the item.
    Using(Arc<dyn Fn(&T) -> String + Send + Sync>),
}

impl<T> Clone for RerankBy<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Field(field) => Self::Field(field.clone()),
            Self::Fields(fields) => Self::Fields(fields.clone()),
            Self::Using(by) => Self::Using(Arc::clone(by)),
        }
    }
}

/// `data_get($item, $key)` with dot notation.
fn data_get<'a>(item: &'a Value, key: &str) -> &'a Value {
    let mut value = item;
    for segment in key.split('.') {
        value = match value {
            Value::Object(map) => map.get(segment).unwrap_or(&Value::Null),
            Value::Array(items) => segment
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get(index))
                .unwrap_or(&Value::Null),
            _ => &Value::Null,
        };
    }
    value
}

fn field_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(true) => "1".to_owned(),
        Value::Bool(false) => String::new(),
        other => other.to_string(),
    }
}

/// The items ordered by relevance to `query`: the collection `rerank()` macro.
///
/// # Errors
///
/// Fails when the reranking fails.
pub async fn rerank_items<T: serde::Serialize + Clone>(
    items: &[T],
    by: &RerankBy<T>,
    query: &str,
    limit: Option<usize>,
    provider: Option<Providers>,
    model: Option<&str>,
    timeout: u64,
) -> laravel::Result<Vec<T>> {
    let documents: Vec<String> = items
        .iter()
        .map(|item| match by {
            RerankBy::Using(by) => by(item),
            RerankBy::Field(field) => field_text(data_get(&json!(item), field)),
            RerankBy::Fields(fields) => {
                let value = json!(item);
                let object: serde_json::Map<String, Value> = fields
                    .iter()
                    .map(|field| (field.clone(), data_get(&value, field).clone()))
                    .collect();
                Value::Object(object).to_string()
            }
        })
        .collect();
    let mut pending = crate::reranking::Reranking::of(documents)?
        .limit(limit)
        .timeout(timeout);
    if let Some(provider) = provider {
        pending = pending.provider(provider);
    }
    if let Some(model) = model {
        pending = pending.model(model);
    }
    let response = pending.rerank(query).await?;
    Ok(response
        .results
        .iter()
        .filter_map(|result| items.get(result.index).cloned())
        .collect())
}

// ---------------------------------------------------------------------------------------------
// SimilaritySearch
// ---------------------------------------------------------------------------------------------

type Search = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = laravel::Result<Vec<Value>>> + Send>> + Send + Sync>;

/// A tool that searches documents similar to the model's query: `SimilaritySearch`.
#[derive(Clone)]
pub struct SimilaritySearch {
    using: Search,
    description: Option<String>,
    rerank: Option<(RerankBy<Value>, Option<usize>)>,
}

impl SimilaritySearch {
    /// Searches with `using`, which returns the matching documents for a query.
    pub fn using<F, Fut>(using: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Vec<Value>>> + Send + 'static,
    {
        Self {
            using: Arc::new(move |query| Box::pin(using(query))),
            description: None,
            rerank: None,
        }
    }

    /// `withDescription()`.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Reranks the results by a field, fields or function: `rerank()`.
    #[must_use]
    pub fn rerank(mut self, by: RerankBy<Value>, limit: Option<usize>) -> Self {
        self.rerank = Some((by, limit));
        self
    }
}

impl Tool for SimilaritySearch {
    fn name(&self) -> String {
        "SimilaritySearch".to_owned()
    }

    fn description(&self) -> String {
        self.description
            .clone()
            .unwrap_or_else(|| "Search for documents similar to a given query.".to_owned())
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let query = request.string("query").unwrap_or_default().to_owned();
        let mut results = (self.using)(query.clone()).await?;
        if results.is_empty() {
            return Ok("No relevant results found.".to_owned());
        }
        if let Some((by, limit)) = &self.rerank {
            results = rerank_items(&results, by, &query, *limit, None, None, 30).await?;
        }
        Ok(format!(
            "Relevant results found. They are listed below in order of relevance:\n\n{}",
            pretty_json(&Value::Array(results))
        ))
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![(
            "query".into(),
            schema.string().description("The search query.").required(),
        )]
    }
}

/// `JSON_PRETTY_PRINT | JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_SLASHES`: PHP indents with four
/// spaces.
fn pretty_json(value: &Value) -> String {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    serde::Serialize::serialize(value, &mut serializer).ok();
    String::from_utf8(out).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// FileStorage
// ---------------------------------------------------------------------------------------------

/// The filesystem tools: `FileStorage`.
#[derive(Debug, Clone, Copy)]
pub struct FileStorage;

impl FileStorage {
    /// Every tool, reading and writing, on a disk (the default one for `None`): `all()`.
    pub fn all(disk: Option<&str>) -> Tools {
        let mut tools = Self::read_only(disk);
        let disk = disk.map(str::to_owned);
        tools.add(WriteFile(disk.clone()));
        tools.add(DeleteFile(disk.clone()));
        tools.add(CopyFile(disk.clone()));
        tools.add(MoveFile(disk));
        tools
    }

    /// The tools that only read: `readOnly()`.
    pub fn read_only(disk: Option<&str>) -> Tools {
        let disk = disk.map(str::to_owned);
        let mut tools = Tools::new();
        tools.add(ListFiles(disk.clone()));
        tools.add(ReadFile(disk.clone()));
        tools.add(FileExists(disk.clone()));
        tools.add(GetFileMetadata(disk.clone()));
        tools.add(GetFileUrl(disk));
        tools
    }
}

fn disk(name: Option<&String>) -> laravel::Result<laravel::storage::Disk> {
    Ok(match name {
        Some(name) => laravel::storage::disk(name)?,
        None => laravel::storage::default_disk()?,
    })
}

fn path_of(request: &Request, key: &str) -> String {
    request.string(key).unwrap_or_default().to_owned()
}

fn path_schema(schema: &JsonSchema, description: &str) -> Properties {
    vec![("path".into(), schema.string().description(description).required())]
}

fn from_to_schema(schema: &JsonSchema) -> Properties {
    vec![
        (
            "from".into(),
            schema
                .string()
                .description("The source file path, relative to the disk root.")
                .required(),
        ),
        (
            "to".into(),
            schema
                .string()
                .description("The destination file path, relative to the disk root.")
                .required(),
        ),
    ]
}

/// `FilesystemTool::fileExists()`.
async fn file_exists(disk: &laravel::storage::Disk, path: &str) -> bool {
    disk.size(path).await.is_ok()
}

const MAX_READ_BYTES: u64 = 256 * 1024;

macro_rules! filesystem_tool {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Default)]
        pub struct $name(pub Option<String>);
    };
}

filesystem_tool!(
    /// `ListFiles`.
    ListFiles
);
filesystem_tool!(
    /// `ReadFile`.
    ReadFile
);
filesystem_tool!(
    /// `FileExists`.
    FileExists
);
filesystem_tool!(
    /// `GetFileMetadata`.
    GetFileMetadata
);
filesystem_tool!(
    /// `GetFileUrl`.
    GetFileUrl
);
filesystem_tool!(
    /// `WriteFile`.
    WriteFile
);
filesystem_tool!(
    /// `DeleteFile`.
    DeleteFile
);
filesystem_tool!(
    /// `CopyFile`.
    CopyFile
);
filesystem_tool!(
    /// `MoveFile`.
    MoveFile
);

impl Tool for ListFiles {
    fn description(&self) -> String {
        "List the files and directories directly within a path on the filesystem disk. Returns a JSON object with separate \"directories\" and \"files\" arrays of paths.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        let recursive = request
            .get("recursive")
            .is_some_and(|value| value.as_bool().unwrap_or(false));
        let directories: Vec<String> = if recursive {
            disk.all_directories(&path).try_collect().await?
        } else {
            disk.directories(&path).try_collect().await?
        };
        let files: Vec<String> = if recursive {
            disk.all_files(&path).try_collect().await?
        } else {
            disk.files(&path).try_collect().await?
        };
        Ok(json!({ "path": path, "directories": directories, "files": files }).to_string())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![
            (
                "path".into(),
                schema
                    .string()
                    .description("The directory path to list, relative to the disk root. Use an empty string to list the disk root.")
                    .required(),
            ),
            (
                "recursive".into(),
                schema
                    .boolean()
                    .description("When true, also include files and directories within all nested subdirectories.")
                    .required(),
            ),
        ]
    }
}

impl Tool for ReadFile {
    fn description(&self) -> String {
        "Read and return the UTF-8 text contents of a file on the filesystem disk. Files larger than 256 KB or that are not valid UTF-8 text (such as images or other binary files) are rejected; use GetFileUrl to access those instead.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        let Ok(size) = disk.size(&path).await else {
            return Ok(format!("File [{path}] does not exist."));
        };
        if size > MAX_READ_BYTES {
            return Ok(format!(
                "File [{path}] is too large to read inline. Use GetFileMetadata or GetFileUrl instead."
            ));
        }
        let contents = disk.get(&path).await.ok();
        Ok(match contents.map(|bytes| String::from_utf8(bytes.to_vec())) {
            Some(Ok(text)) => text,
            _ => format!("File [{path}] appears to be binary and cannot be read as text. Use GetFileUrl to access it."),
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        path_schema(schema, "The file path to read, relative to the disk root.")
    }
}

impl Tool for FileExists {
    fn description(&self) -> String {
        "Determine whether a file exists on the filesystem disk.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        Ok(if file_exists(&disk, &path).await {
            format!("File [{path}] exists.")
        } else {
            format!("File [{path}] does not exist.")
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        path_schema(schema, "The file path to check, relative to the disk root.")
    }
}

impl Tool for GetFileMetadata {
    fn description(&self) -> String {
        "Get metadata for a file (size in bytes, last modified time, MIME type, visibility) without reading its contents. Use ReadFile to read the contents.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        let Ok(size) = disk.size(&path).await else {
            return Ok(format!("File [{path}] does not exist."));
        };
        let last_modified = disk
            .last_modified(&path)
            .await
            .ok()
            .flatten()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs());
        let mime_type = disk.mime_type(&path).await.ok().flatten();
        Ok(json!({
            "path": path,
            "size": size,
            "last_modified": last_modified,
            "mime_type": mime_type,
            "visibility": Value::Null,
        })
        .to_string())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        path_schema(schema, "The file path to inspect, relative to the disk root.")
    }
}

impl Tool for GetFileUrl {
    fn description(&self) -> String {
        "Generate a URL for accessing a file on the filesystem disk. Disks that do not support URLs return an explanatory message instead of a URL.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        if !file_exists(&disk, &path).await {
            return Ok(format!("File [{path}] does not exist."));
        }
        let minutes = request.get("expires_in_minutes").and_then(Value::as_i64).unwrap_or(0);
        let url = if minutes > 0 {
            #[allow(clippy::cast_sign_loss)]
            let duration = std::time::Duration::from_secs(minutes as u64 * 60);
            disk.temporary_url(&path, duration).await
        } else {
            disk.url(&path).await
        };
        Ok(match url {
            Ok(url) => url,
            Err(error) => format!("Unable to generate a URL for [{path}]: {error}"),
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![
            ("path".into(), schema.string().description("The file path, relative to the disk root.").required()),
            (
                "expires_in_minutes".into(),
                schema
                    .union(["integer", "null"])
                    .description("Number of minutes a temporary signed URL stays valid, or null for the disk's standard (non-expiring) URL.")
                    .required(),
            ),
        ]
    }
}

impl Tool for WriteFile {
    fn description(&self) -> String {
        "Write UTF-8 text contents to a file on the filesystem disk, creating it (and any parent directories) or overwriting it if it already exists.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        let contents = path_of(&request, "contents");
        if disk.put(&path, contents.clone().into_bytes()).await.is_err() {
            return Ok(format!("Unable to write [{path}]."));
        }
        Ok(format!("Wrote {} bytes to [{path}].", contents.len()))
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![
            (
                "path".into(),
                schema
                    .string()
                    .description("The file path to write to, relative to the disk root.")
                    .required(),
            ),
            (
                "contents".into(),
                schema
                    .string()
                    .description("The UTF-8 text contents to write to the file.")
                    .required(),
            ),
        ]
    }
}

impl Tool for DeleteFile {
    fn description(&self) -> String {
        "Permanently delete a file from the filesystem disk. This cannot be undone.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let path = path_of(&request, "path");
        if !file_exists(&disk, &path).await {
            return Ok(format!("File [{path}] does not exist."));
        }
        Ok(match disk.delete(&path).await {
            Ok(()) => format!("Deleted [{path}]."),
            Err(_) => format!("Unable to delete [{path}]."),
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        path_schema(schema, "The file path to delete, relative to the disk root.")
    }
}

impl Tool for CopyFile {
    fn description(&self) -> String {
        "Copy a file to a new path on the filesystem disk. The source file is left unchanged.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let (from, to) = (path_of(&request, "from"), path_of(&request, "to"));
        if !file_exists(&disk, &from).await {
            return Ok(format!("File [{from}] does not exist."));
        }
        Ok(match disk.copy(&from, &to).await {
            Ok(()) => format!("Copied [{from}] to [{to}]."),
            Err(error) => format!("Unable to copy [{from}] to [{to}]: {error}"),
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        from_to_schema(schema)
    }
}

impl Tool for MoveFile {
    fn description(&self) -> String {
        "Move or rename a file on the filesystem disk. The file no longer exists at its original path.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let disk = disk(self.0.as_ref())?;
        let (from, to) = (path_of(&request, "from"), path_of(&request, "to"));
        if !file_exists(&disk, &from).await {
            return Ok(format!("File [{from}] does not exist."));
        }
        Ok(match disk.move_to(&from, &to).await {
            Ok(()) => format!("Moved [{from}] to [{to}]."),
            Err(error) => format!("Unable to move [{from}] to [{to}]: {error}"),
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        from_to_schema(schema)
    }
}
