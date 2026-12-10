//! Files stored with a provider: `Laravel\Ai\Files`, the file gateways of OpenAI, Anthropic and
//! Gemini, their events and the fake.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::config;
use crate::error::AiError;
use crate::events;
use crate::files::{Document, File};
use crate::gateway::{DEFAULT_ERROR_HANDLING, ErrorHandling, json_body, send};
use crate::lab::Provider;
use crate::testing;

/// A provider's record of a file: `FileResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileResponse {
    /// The file's ID.
    pub id: String,
    /// The MIME type, when the provider says.
    pub mime: Option<String>,
    /// The content, which only fakes have.
    pub content: Option<String>,
}

impl FileResponse {
    /// A file record.
    pub fn new(id: impl Into<String>, mime: Option<&str>, content: Option<&str>) -> Self {
        Self {
            id: id.into(),
            mime: mime.map(str::to_owned),
            content: content.map(str::to_owned),
        }
    }

    /// `mimeType()`.
    pub fn mime_type(&self) -> Option<&str> {
        self.mime.as_deref()
    }
}

/// A file uploaded to a provider: `StoredFileResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFileResponse {
    /// The provider's ID for the file.
    pub id: String,
}

impl StoredFileResponse {
    /// `id()`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The file as an attachment of prompts: a provider document.
    pub fn as_document(&self) -> File {
        Document::from_id(self.id.clone())
    }
}

// ---------------------------------------------------------------------------------------------
// Fake
// ---------------------------------------------------------------------------------------------

/// What a faked `Files::get` returns: the content, a whole response, or a function of the ID.
#[derive(Clone)]
pub enum FakeFileResponse {
    /// The content, as a `text/plain` file.
    Content(String),
    /// A whole response.
    Response(FileResponse),
    /// A function of the file ID; `None` gives the default fake.
    Using(RespondToId),
}

/// A function that answers a faked retrieval.
pub type RespondToId = Arc<dyn Fn(&str) -> Option<FakeFileResponse> + Send + Sync>;

impl std::fmt::Debug for FakeFileResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Content(content) => formatter.debug_tuple("Content").field(content).finish(),
            Self::Response(response) => formatter.debug_tuple("Response").field(response).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl FakeFileResponse {
    /// A response built from the file ID.
    pub fn using(respond: impl Fn(&str) -> Option<Self> + Send + Sync + 'static) -> Self {
        Self::Using(Arc::new(respond))
    }
}

impl From<&str> for FakeFileResponse {
    fn from(content: &str) -> Self {
        Self::Content(content.to_owned())
    }
}

impl From<String> for FakeFileResponse {
    fn from(content: String) -> Self {
        Self::Content(content)
    }
}

impl From<FileResponse> for FakeFileResponse {
    fn from(response: FileResponse) -> Self {
        Self::Response(response)
    }
}

enum Responses {
    List(Vec<FakeFileResponse>),
    Using(RespondToId),
}

struct FakeGateway {
    responses: Responses,
    index: usize,
    prevent_stray: bool,
}

/// The file fakes of one application: `InteractsWithFakeFiles`.
#[derive(Default)]
pub(crate) struct FileFakes {
    gateway: Option<FakeGateway>,
    uploads: Vec<File>,
    deletions: Vec<String>,
}

fn with_fakes<T>(change: impl FnOnce(&mut FileFakes) -> T) -> T {
    testing::state().with(|state| change(&mut state.files))
}

/// Faked files: `FakeFileGateway`.
#[derive(Debug, Clone, Copy)]
pub struct FilesFake;

impl FilesFake {
    /// Whether a retrieval without a fake response left fails: `preventStrayOperations()`.
    #[must_use]
    pub fn prevent_stray_operations(self, prevent: bool) -> Self {
        with_fakes(|fakes| {
            if let Some(gateway) = &mut fakes.gateway {
                gateway.prevent_stray = prevent;
            }
        });
        self
    }
}

/// A file ID, or a test of one, for the deletion assertions.
pub trait FileIdMatcher {
    /// Whether `id` matches.
    fn matches(&self, id: &str) -> bool;
}

impl FileIdMatcher for &str {
    fn matches(&self, id: &str) -> bool {
        *self == id
    }
}

impl FileIdMatcher for String {
    fn matches(&self, id: &str) -> bool {
        self == id
    }
}

impl<F: Fn(&str) -> bool> FileIdMatcher for F {
    fn matches(&self, id: &str) -> bool {
        self(id)
    }
}

/// Files stored with a provider: `Laravel\Ai\Files`.
#[derive(Debug, Clone, Copy)]
pub struct Files;

impl Files {
    /// The provider's record of a file: `Files::get()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider doesn't manage files or the request fails.
    pub async fn get(file_id: &str, provider: Option<&str>) -> laravel::Result<FileResponse> {
        let provider = file_provider(provider)?;
        if Self::is_faked() {
            return fake_get(file_id);
        }
        let id = resource_id(file_id)?;
        match provider.driver() {
            "anthropic" => {
                let response = send(provider.name(), &ANTHROPIC_ERRORS, || {
                    anthropic(&provider).get(format!("files/{id}"))
                })
                .await?;
                let data = json_body(&response)?;
                Ok(FileResponse::new(text(&data["id"]), data["mime_type"].as_str(), None))
            }
            "gemini" => {
                let id = gemini_id(file_id)?;
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    crate::gateway::gemini::request(&provider, 60).get(id.clone())
                })
                .await?;
                let data = json_body(&response)?;
                Ok(FileResponse::new(text(&data["name"]), data["mimeType"].as_str(), None))
            }
            "openrouter" => {
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    openrouter(&provider).get(format!("files/{id}"))
                })
                .await?;
                let data = json_body(&response)?;
                Ok(FileResponse::new(text(&data["id"]), data["mime_type"].as_str(), None))
            }
            _ => {
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    crate::gateway::openai::request(&provider, 60).get(format!("files/{id}"))
                })
                .await?;
                let data = json_body(&response)?;
                Ok(FileResponse::new(text(&data["id"]), None, None))
            }
        }
    }

    /// Uploads a file: `Files::put()`. `mime` and `name` replace the file's own.
    ///
    /// # Errors
    ///
    /// Fails when the provider doesn't manage files, the file can't be read, or the upload fails.
    pub async fn put(
        file: File,
        mime: Option<&str>,
        name: Option<&str>,
        provider: Option<&str>,
    ) -> laravel::Result<StoredFileResponse> {
        let mut file = file;
        if let Some(name) = name {
            file = file.named(name);
        }
        if let Some(mime) = mime {
            file = file.mime(mime);
        }
        let provider = file_provider(provider)?;
        put_file(&provider, file).await
    }

    /// Uploads raw content as a document: `Files::put()` with a string.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn put_content(
        content: impl AsRef<[u8]>,
        mime: Option<&str>,
        name: Option<&str>,
        provider: Option<&str>,
    ) -> laravel::Result<StoredFileResponse> {
        Self::put(Document::from_bytes(content.as_ref(), mime), mime, name, provider).await
    }

    /// Uploads an uploaded file: `Files::put()` with an `UploadedFile`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn put_upload(
        upload: &laravel::http::UploadedFile,
        mime: Option<&str>,
        name: Option<&str>,
        provider: Option<&str>,
    ) -> laravel::Result<StoredFileResponse> {
        let file = Document::from_path(upload.path().to_string_lossy().into_owned())
            .named(upload.client_name())
            .mime(upload.client_content_type().unwrap_or("application/octet-stream"));
        Self::put(file, mime, name, provider).await
    }

    /// Uploads a local file: `Files::putFromPath()`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn put_from_path(
        path: impl Into<String>,
        mime: Option<&str>,
        name: Option<&str>,
        provider: Option<&str>,
    ) -> laravel::Result<StoredFileResponse> {
        Self::put(Document::from_path(path), mime, name, provider).await
    }

    /// Uploads a file from a disk: `Files::putFromStorage()`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn put_from_storage(
        path: impl Into<String>,
        disk: Option<&str>,
        name: Option<&str>,
        provider: Option<&str>,
    ) -> laravel::Result<StoredFileResponse> {
        Self::put(Document::from_storage(path, disk), None, name, provider).await
    }

    /// Deletes a file: `Files::delete()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider doesn't manage files or the request fails.
    pub async fn delete(file_id: &str, provider: Option<&str>) -> laravel::Result<()> {
        let provider = file_provider(provider)?;
        let invocation_id = laravel::str::uuid7().to_string();
        let faked = Self::is_faked();
        if faked {
            with_fakes(|fakes| fakes.deletions.push(file_id.to_owned()));
        } else {
            match provider.driver() {
                "anthropic" => {
                    let id = resource_id(file_id)?;
                    send(provider.name(), &ANTHROPIC_ERRORS, || {
                        anthropic(&provider).delete(format!("files/{id}"))
                    })
                    .await?;
                }
                "gemini" => {
                    let id = gemini_id(file_id)?;
                    send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                        crate::gateway::gemini::request(&provider, 60).delete(id.clone())
                    })
                    .await?;
                }
                "openrouter" => {
                    let id = resource_id(file_id)?;
                    send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                        openrouter(&provider).delete(format!("files/{id}"))
                    })
                    .await?;
                }
                _ => {
                    let id = resource_id(file_id)?;
                    send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                        crate::gateway::openai::request(&provider, 60).delete(format!("files/{id}"))
                    })
                    .await?;
                }
            }
        }
        events::dispatch(events::FileDeleted {
            invocation_id,
            provider: provider.name().to_owned(),
            file_id: file_id.to_owned(),
        })
        .await
    }

    /// Fakes the files of the running application; `get` answers with `responses` in order,
    /// then with fake ones: `Files::fake()`.
    pub fn fake<T: Into<FakeFileResponse>>(responses: impl IntoIterator<Item = T>) -> FilesFake {
        Self::fake_with(Responses::List(responses.into_iter().map(Into::into).collect()))
    }

    /// Fakes the files, `get` answered by `respond`: `Files::fake(fn ($id) => ...)`.
    pub fn fake_using(respond: impl Fn(&str) -> Option<FakeFileResponse> + Send + Sync + 'static) -> FilesFake {
        Self::fake_with(Responses::Using(Arc::new(respond)))
    }

    fn fake_with(responses: Responses) -> FilesFake {
        with_fakes(|fakes| {
            fakes.gateway = Some(FakeGateway {
                responses,
                index: 0,
                prevent_stray: false,
            });
        });
        FilesFake
    }

    /// The ID a faked upload gets: `fake_file_` and the MD5 of `for`: `Files::fakeId()`.
    pub fn fake_id(of: &str) -> String {
        use md5::Digest;
        let digest = md5::Md5::digest(of.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("fake_file_{hex}")
    }

    /// Whether files are faked: `isFaked()`.
    pub fn is_faked() -> bool {
        laravel::context::Context::current().is_some() && with_fakes(|fakes| fakes.gateway.is_some())
    }

    /// Asserts an upload matched: `assertStored()`.
    ///
    /// # Panics
    ///
    /// Panics when none did.
    #[track_caller]
    pub fn assert_stored(matches: impl Fn(&File) -> bool) {
        assert!(
            with_fakes(|fakes| fakes.uploads.iter().any(matches)),
            "An expected file upload was not recorded."
        );
    }

    /// Asserts no upload matched: `assertNotStored()`.
    ///
    /// # Panics
    ///
    /// Panics when one did.
    #[track_caller]
    pub fn assert_not_stored(matches: impl Fn(&File) -> bool) {
        assert!(
            !with_fakes(|fakes| fakes.uploads.iter().any(matches)),
            "An unexpected file upload was recorded."
        );
    }

    /// Asserts nothing was uploaded: `assertNothingStored()`.
    ///
    /// # Panics
    ///
    /// Panics when something was.
    #[track_caller]
    pub fn assert_nothing_stored() {
        assert!(
            with_fakes(|fakes| fakes.uploads.is_empty()),
            "Unexpected file uploads were recorded."
        );
    }

    /// Asserts a deletion matched an ID or a test: `assertDeleted()`.
    ///
    /// # Panics
    ///
    /// Panics when none did.
    #[track_caller]
    pub fn assert_deleted(file: impl FileIdMatcher) {
        assert!(
            with_fakes(|fakes| fakes.deletions.iter().any(|id| file.matches(id))),
            "An expected file deletion was not recorded."
        );
    }

    /// Asserts no deletion matched: `assertNotDeleted()`.
    ///
    /// # Panics
    ///
    /// Panics when one did.
    #[track_caller]
    pub fn assert_not_deleted(file: impl FileIdMatcher) {
        assert!(
            !with_fakes(|fakes| fakes.deletions.iter().any(|id| file.matches(id))),
            "An unexpected file deletion was recorded."
        );
    }

    /// Asserts nothing was deleted: `assertNothingDeleted()`.
    ///
    /// # Panics
    ///
    /// Panics when something was.
    #[track_caller]
    pub fn assert_nothing_deleted() {
        assert!(
            with_fakes(|fakes| fakes.deletions.is_empty()),
            "Unexpected file deletions were recorded."
        );
    }
}

fn fake_get(file_id: &str) -> laravel::Result<FileResponse> {
    let (response, prevent) = with_fakes(|fakes| {
        let Some(gateway) = fakes.gateway.as_mut() else {
            return (None, false);
        };
        let response = match &gateway.responses {
            Responses::List(list) => list.get(gateway.index).cloned(),
            Responses::Using(respond) => respond(file_id),
        };
        gateway.index += 1;
        (response, gateway.prevent_stray)
    });
    let mut response = response;
    while let Some(FakeFileResponse::Using(respond)) = response {
        response = respond(file_id);
    }
    match response {
        Some(FakeFileResponse::Response(response)) => Ok(response),
        Some(FakeFileResponse::Content(content)) => Ok(FileResponse::new(file_id, Some("text/plain"), Some(&content))),
        Some(FakeFileResponse::Using(_)) => unreachable!("functions are called above"),
        None if prevent => Err(AiError::Unsupported("Attempted file retrieval without a fake response.".into()).into()),
        None => Ok(FileResponse::new(file_id, Some("text/plain"), Some("fake-content"))),
    }
}

/// `ManagesFiles::putFile()`: the gateway between the events.
pub(crate) async fn put_file(provider: &Provider, file: File) -> laravel::Result<StoredFileResponse> {
    let invocation_id = laravel::str::uuid7().to_string();
    let faked = Files::is_faked();
    if faked {
        with_fakes(|fakes| fakes.uploads.push(file.clone()));
    }
    events::dispatch(events::StoringFile {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        file: file.clone(),
    })
    .await?;
    let result = if faked {
        match file.file_name() {
            Some(name) => Ok(StoredFileResponse {
                id: Files::fake_id(&name),
            }),
            None => file.content().await.map(|content| StoredFileResponse {
                id: Files::fake_id(&String::from_utf8_lossy(&content)),
            }),
        }
    } else {
        upload(provider, &file).await
    };
    match result {
        Ok(response) => {
            events::dispatch(events::FileStored {
                invocation_id,
                provider: provider.name().to_owned(),
                file,
                response: response.clone(),
            })
            .await?;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::StoringFileFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                file,
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

/// The gateways' `putFile()`.
async fn upload(provider: &Provider, file: &File) -> laravel::Result<StoredFileResponse> {
    // `prepareStorableFile()`.
    let inlined = file.inlined(true).await?;
    let content = file_content(&inlined).await?;
    let mime = inlined
        .mime
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let name = file.file_name().unwrap_or_else(|| "file".to_owned());
    let headers: Vec<(String, String)> = file
        .headers
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                value.as_str().map_or_else(|| value.to_string(), str::to_owned),
            )
        })
        .collect();
    let attachment = || laravel::http::client::Attachment::from_data(content.clone(), name.clone()).mime(mime.clone());
    let fields = |options: &Map<String, Value>| -> Vec<(String, String)> { flatten("", options) };
    let with_headers = |mut request: laravel::http::client::PendingRequest| {
        for (key, value) in &headers {
            request = request.header(key, value);
        }
        request
    };
    let id = match provider.driver() {
        "anthropic" => {
            let form = fields(&file.provider_options);
            let response = send(provider.name(), &ANTHROPIC_ERRORS, || {
                with_headers(anthropic(provider))
                    .post("files")
                    .attach("file", attachment())
                    .form(form.clone())
            })
            .await?;
            text(&json_body(&response)?["id"])
        }
        "gemini" => {
            let base = provider
                .config()
                .url
                .clone()
                .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".to_owned());
            let upload_url = format!(
                "{}/files",
                base.trim_end_matches('/').replace("/v1beta", "/upload/v1beta")
            );
            let mut options = Map::new();
            options.insert("file".into(), json!({ "display_name": name }));
            let options = match replace_recursive(Value::Object(options), Value::Object(file.provider_options.clone()))
            {
                Value::Object(options) => options,
                _ => Map::new(),
            };
            let form = fields(&options);
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                with_headers(crate::gateway::gemini::request(provider, 60))
                    .post(upload_url.clone())
                    .attach("file", attachment())
                    .form(form.clone())
            })
            .await?;
            text(&json_body(&response)?["file"]["name"])
        }
        "openrouter" => {
            let form = fields(&file.provider_options);
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                with_headers(openrouter(provider))
                    .post("files")
                    .attach("file", attachment())
                    .form(form.clone())
            })
            .await?;
            text(&json_body(&response)?["id"])
        }
        _ => {
            let mut options = Map::new();
            options.insert(
                "purpose".into(),
                json!(if provider.driver() == "azure" {
                    "assistants"
                } else {
                    "user_data"
                }),
            );
            for (key, value) in &file.provider_options {
                options.insert(key.clone(), value.clone());
            }
            let form = fields(&options);
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                with_headers(crate::gateway::openai::request(provider, 60))
                    .post("files")
                    .attach("file", attachment())
                    .form(form.clone())
            })
            .await?;
            text(&json_body(&response)?["id"])
        }
    };
    Ok(StoredFileResponse { id })
}

async fn file_content(file: &File) -> laravel::Result<Vec<u8>> {
    file.content().await
}

/// Multipart fields of nested options, as Laravel names them: `file[display_name]`.
fn flatten(prefix: &str, options: &Map<String, Value>) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    for (key, value) in options {
        let name = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}[{key}]")
        };
        match value {
            Value::Object(map) => fields.extend(flatten(&name, map)),
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let mut single = Map::new();
                    single.insert(index.to_string(), item.clone());
                    fields.extend(flatten(&name, &single));
                }
            }
            Value::Null => {}
            Value::String(text) => fields.push((name, text.clone())),
            Value::Bool(flag) => fields.push((name, if *flag { "1".into() } else { String::new() })),
            other => fields.push((name, other.to_string())),
        }
    }
    fields
}

fn replace_recursive(base: Value, replacements: Value) -> Value {
    match (base, replacements) {
        (Value::Object(mut base), Value::Object(replacements)) => {
            for (key, value) in replacements {
                let merged = match base.remove(&key) {
                    Some(existing) => replace_recursive(existing, value),
                    None => value,
                };
                base.insert(key, merged);
            }
            Value::Object(base)
        }
        (_, replacement) => replacement,
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// `EncodesResourceIds::resourceId()`.
pub(crate) fn resource_id(id: &str) -> laravel::Result<String> {
    if matches!(id, "" | "." | "..") {
        return Err(AiError::InvalidArgument(format!("[{id}] is not a valid provider resource ID.")).into());
    }
    let mut encoded = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(encoded)
}

/// `GeminiFileGateway::normalizeFileId()`.
fn gemini_id(id: &str) -> laravel::Result<String> {
    Ok(format!(
        "files/{}",
        resource_id(id.strip_prefix("files/").unwrap_or(id))?
    ))
}

/// The Anthropic files client, with the files beta header.
fn anthropic(provider: &Provider) -> laravel::http::client::PendingRequest {
    crate::gateway::anthropic::request(provider, 60).header("anthropic-beta", "files-api-2025-04-14")
}

/// `OpenRouterFileGateway`'s client: the Files API rejects the in-region endpoints with a 403,
/// so its base URL is fixed.
fn openrouter(provider: &Provider) -> laravel::http::client::PendingRequest {
    crate::gateway::client(
        provider,
        "https://openrouter.ai/api/v1",
        crate::gateway::completions::bearer_headers(provider, true),
        60,
    )
}

/// Anthropic's own "overloaded" status, 529, and the shared gateway codes.
const ANTHROPIC_ERRORS: ErrorHandling = ErrorHandling {
    overloaded_status_codes: &[529, 502, 503, 504, 520, 522, 524],
    insufficient_credit_patterns: &[],
};

/// `ensureProviderSupports(FileProvider::class, 'file management')`.
fn file_provider(name: Option<&str>) -> laravel::Result<Provider> {
    let config = config::current();
    let name = name.map_or_else(|| config.default.clone(), str::to_owned);
    let provider = Provider::named(&config, &name);
    if matches!(
        provider.driver(),
        "openai" | "azure" | "anthropic" | "gemini" | "openrouter"
    ) {
        Ok(provider)
    } else {
        Err(AiError::Unsupported(format!(
            "Provider [{name}] does not support file management in this release of laravel-ai."
        ))
        .into())
    }
}
