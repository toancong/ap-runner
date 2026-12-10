//! Vector stores: `Laravel\Ai\Stores` and `Store`, the store gateways of OpenAI and Gemini,
//! their events and the fake.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::Stream;
use serde_json::{Map, Value, json};

use crate::config;
use crate::error::AiError;
use crate::events;
use crate::files::File;
use crate::gateway::{DEFAULT_ERROR_HANDLING, json_body, send};
use crate::lab::Provider;
use crate::stored_files::{Files, StoredFileResponse, resource_id};
use crate::testing;

/// How many of a store's files are processed: `StoreFileCounts`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreFileCounts {
    /// Processed files.
    pub completed: u64,
    /// Files being processed.
    pub pending: u64,
    /// Files that failed.
    pub failed: u64,
}

/// A document's state in a store: `StoreDocumentStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreDocumentStatus {
    /// `completed`.
    Completed,
    /// `pending`.
    Pending,
    /// `failed`.
    Failed,
}

impl StoreDocumentStatus {
    /// The value: `completed`, `pending` or `failed`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Pending => "pending",
            Self::Failed => "failed",
        }
    }
}

/// A document in a store: `StoreDocument`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreDocument {
    /// The document's ID.
    pub id: String,
    /// The file's ID, when the provider says.
    pub file_id: Option<String>,
    /// The state.
    pub status: Option<StoreDocumentStatus>,
    /// The metadata.
    pub metadata: Map<String, Value>,
}

impl StoreDocument {
    /// `completed()`.
    pub fn completed(&self) -> bool {
        self.status == Some(StoreDocumentStatus::Completed)
    }

    /// `toArray()`.
    pub fn to_array(&self) -> Value {
        json!({
            "id": self.id,
            "file_id": self.file_id,
            "status": self.status.map(StoreDocumentStatus::as_str),
            "metadata": self.metadata,
        })
    }
}

/// A file added to a store: `AddedDocumentResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedDocumentResponse {
    /// The document's ID in the store.
    pub id: String,
    /// The file's ID.
    pub file_id: Option<String>,
}

/// What a store adds: a file to upload first, or the ID of a file the provider stores.
#[derive(Debug, Clone)]
pub enum StoreFile {
    /// A file to upload.
    File(Box<File>),
    /// A provider file's ID.
    Id(String),
}

impl From<File> for StoreFile {
    fn from(file: File) -> Self {
        match &file.source {
            crate::files::FileSource::Provider { id } => Self::Id(id.clone()),
            _ => Self::File(Box::new(file)),
        }
    }
}

impl From<&str> for StoreFile {
    fn from(id: &str) -> Self {
        Self::Id(id.to_owned())
    }
}

impl From<String> for StoreFile {
    fn from(id: String) -> Self {
        Self::Id(id)
    }
}

impl From<&StoredFileResponse> for StoreFile {
    fn from(file: &StoredFileResponse) -> Self {
        Self::Id(file.id.clone())
    }
}

impl From<StoredFileResponse> for StoreFile {
    fn from(file: StoredFileResponse) -> Self {
        Self::Id(file.id)
    }
}

/// A document to remove from a store: its ID, or a response or document that has one.
#[derive(Debug, Clone)]
pub struct DocumentId {
    id: String,
    file_id: Option<String>,
}

impl From<&str> for DocumentId {
    fn from(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            file_id: None,
        }
    }
}

impl From<String> for DocumentId {
    fn from(id: String) -> Self {
        Self { id, file_id: None }
    }
}

impl From<&AddedDocumentResponse> for DocumentId {
    fn from(added: &AddedDocumentResponse) -> Self {
        Self {
            id: added.id.clone(),
            file_id: added.file_id.clone(),
        }
    }
}

impl From<&StoreDocument> for DocumentId {
    fn from(document: &StoreDocument) -> Self {
        Self {
            id: document.id.clone(),
            file_id: None,
        }
    }
}

/// A vector store: `Laravel\Ai\Store`.
#[derive(Debug, Clone, PartialEq)]
pub struct Store {
    provider: Provider,
    /// The store's ID.
    pub id: String,
    /// The store's name.
    pub name: Option<String>,
    /// How many of its files are processed.
    pub file_counts: StoreFileCounts,
    /// Whether it's ready for searches.
    pub ready: bool,
}

impl Store {
    /// The provider's name.
    pub fn provider(&self) -> &str {
        self.provider.name()
    }

    /// Adds a file, uploading it first unless it's a provider file: `add()`.
    ///
    /// # Errors
    ///
    /// Fails when the upload or the request fails.
    pub async fn add(
        &self,
        file: impl Into<StoreFile>,
        metadata: Map<String, Value>,
    ) -> laravel::Result<AddedDocumentResponse> {
        let file_id = match file.into() {
            StoreFile::File(file) => Files::put(*file, None, None, Some(self.provider.name())).await?.id,
            StoreFile::Id(id) => id,
        };
        if Stores::is_faked() {
            with_fakes(|fakes| fakes.additions.push((self.id.clone(), file_id.clone())));
        }
        let document_id = add_file(&self.provider, &self.id, &file_id, metadata).await?;
        Ok(AddedDocumentResponse {
            id: document_id,
            file_id: Some(file_id),
        })
    }

    /// The store's documents, page by page as they're read: `documents()`.
    pub fn documents(&self) -> impl Stream<Item = laravel::Result<StoreDocument>> + Send + 'static {
        list_files(self.provider.clone(), self.id.clone())
    }

    /// Removes a document, and its file with `delete_file`: `remove()`.
    ///
    /// # Errors
    ///
    /// Fails when a request fails.
    pub async fn remove(&self, document: impl Into<DocumentId>, delete_file: bool) -> laravel::Result<bool> {
        let document = document.into();
        let removed = remove_file(&self.provider, &self.id, &document.id).await?;
        if delete_file && removed {
            let file_id = document.file_id.unwrap_or_else(|| document.id.clone());
            Files::delete(&file_id, Some(self.provider.name())).await?;
        }
        Ok(removed)
    }

    /// The store, read again: `refresh()`.
    ///
    /// # Errors
    ///
    /// Fails when the request fails.
    pub async fn refresh(&self) -> laravel::Result<Self> {
        get_store(&self.provider, &self.id).await
    }

    /// Deletes the store: `delete()`.
    ///
    /// # Errors
    ///
    /// Fails when the request fails.
    pub async fn delete(&self) -> laravel::Result<bool> {
        delete_store(&self.provider, &self.id).await
    }

    fn expected_file_id(file: &str) -> String {
        if file.starts_with("fake_file_") {
            file.to_owned()
        } else {
            Files::fake_id(file)
        }
    }

    /// Asserts a file was added to this store, by name, fake ID or test: `assertAdded()`.
    ///
    /// # Panics
    ///
    /// Panics when none was.
    #[track_caller]
    pub fn assert_added(&self, file: impl StoreFileMatcher) {
        assert!(self.added(&file), "An expected file addition was not recorded.");
    }

    /// `assertNotAdded()`.
    ///
    /// # Panics
    ///
    /// Panics when one was.
    #[track_caller]
    pub fn assert_not_added(&self, file: impl StoreFileMatcher) {
        assert!(!self.added(&file), "An unexpected file addition was recorded.");
    }

    /// Asserts a document was removed from this store: `assertRemoved()`.
    ///
    /// # Panics
    ///
    /// Panics when none was.
    #[track_caller]
    pub fn assert_removed(&self, document: impl StoreFileMatcher) {
        assert!(self.removed(&document), "An expected file removal was not recorded.");
    }

    /// `assertNotRemoved()`.
    ///
    /// # Panics
    ///
    /// Panics when one was.
    #[track_caller]
    pub fn assert_not_removed(&self, document: impl StoreFileMatcher) {
        assert!(!self.removed(&document), "An unexpected file removal was recorded.");
    }

    fn added(&self, file: &impl StoreFileMatcher) -> bool {
        with_fakes(|fakes| {
            fakes
                .additions
                .iter()
                .any(|(store, id)| *store == self.id && file.matches_file(id))
        })
    }

    fn removed(&self, file: &impl StoreFileMatcher) -> bool {
        with_fakes(|fakes| {
            fakes
                .removals
                .iter()
                .any(|(store, id)| *store == self.id && file.matches_file(id))
        })
    }
}

/// A file for the store assertions: a name or fake ID, or a test of the ID.
pub trait StoreFileMatcher {
    /// Whether the recorded file ID matches.
    fn matches_file(&self, id: &str) -> bool;
}

impl StoreFileMatcher for &str {
    fn matches_file(&self, id: &str) -> bool {
        Store::expected_file_id(self) == id
    }
}

impl StoreFileMatcher for String {
    fn matches_file(&self, id: &str) -> bool {
        Store::expected_file_id(self) == id
    }
}

impl<F: Fn(&str) -> bool> StoreFileMatcher for F {
    fn matches_file(&self, id: &str) -> bool {
        self(id)
    }
}

// ---------------------------------------------------------------------------------------------
// Stores and the fake
// ---------------------------------------------------------------------------------------------

/// What a faked `Stores::get` returns: the store's name, a whole store, or a function of the ID.
#[derive(Clone)]
pub enum FakeStoreResponse {
    /// The store's name.
    Name(String),
    /// A whole store.
    Store(Box<Store>),
    /// A function of the store ID; `None` gives the default fake.
    Using(RespondToStoreId),
}

/// A function that answers a faked store retrieval.
pub type RespondToStoreId = Arc<dyn Fn(&str) -> Option<FakeStoreResponse> + Send + Sync>;

impl std::fmt::Debug for FakeStoreResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => formatter.debug_tuple("Name").field(name).finish(),
            Self::Store(store) => formatter.debug_tuple("Store").field(store).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl FakeStoreResponse {
    /// A response built from the store ID.
    pub fn using(respond: impl Fn(&str) -> Option<Self> + Send + Sync + 'static) -> Self {
        Self::Using(Arc::new(respond))
    }
}

impl From<&str> for FakeStoreResponse {
    fn from(name: &str) -> Self {
        Self::Name(name.to_owned())
    }
}

impl From<String> for FakeStoreResponse {
    fn from(name: String) -> Self {
        Self::Name(name)
    }
}

impl From<Store> for FakeStoreResponse {
    fn from(store: Store) -> Self {
        Self::Store(Box::new(store))
    }
}

enum Responses {
    List(Vec<FakeStoreResponse>),
    Using(RespondToStoreId),
}

struct FakeGateway {
    responses: Responses,
    index: usize,
    prevent_stray: bool,
    documents: BTreeMap<String, BTreeMap<String, StoreDocument>>,
}

/// A recorded store creation: its name, description, file IDs and idle expiry.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreCreation {
    /// The name.
    pub name: String,
    /// The description.
    pub description: Option<String>,
    /// The file IDs.
    pub file_ids: Vec<String>,
    /// How long it may be idle before it expires.
    pub expires_when_idle_for: Option<Duration>,
}

/// The store fakes of one application: `InteractsWithFakeStores`.
#[derive(Default)]
pub(crate) struct StoreFakes {
    gateway: Option<FakeGateway>,
    creations: Vec<StoreCreation>,
    deletions: Vec<String>,
    additions: Vec<(String, String)>,
    removals: Vec<(String, String)>,
}

fn with_fakes<T>(change: impl FnOnce(&mut StoreFakes) -> T) -> T {
    testing::state().with(|state| change(&mut state.stores))
}

/// Faked stores: `FakeStoreGateway`.
#[derive(Debug, Clone, Copy)]
pub struct StoresFake;

impl StoresFake {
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

    /// Documents a store already has: `withDocuments()`.
    #[must_use]
    pub fn with_documents(self, store_id: &str, documents: impl IntoIterator<Item = StoreDocument>) -> Self {
        with_fakes(|fakes| {
            if let Some(gateway) = &mut fakes.gateway {
                let store = gateway.documents.entry(store_id.to_owned()).or_default();
                for document in documents {
                    store.insert(document.id.clone(), document);
                }
            }
        });
        self
    }
}

/// A store name or ID, or a test of it, for the store assertions.
pub trait StoreMatcher {
    /// Whether a created store matches.
    fn matches_creation(&self, creation: &StoreCreation) -> bool;
    /// Whether a deleted store ID matches.
    fn matches_id(&self, id: &str) -> bool;
}

impl StoreMatcher for &str {
    fn matches_creation(&self, creation: &StoreCreation) -> bool {
        creation.name == *self
    }

    fn matches_id(&self, id: &str) -> bool {
        *self == id
    }
}

impl<F: Fn(&StoreCreation) -> bool> StoreMatcher for F {
    fn matches_creation(&self, creation: &StoreCreation) -> bool {
        self(creation)
    }

    fn matches_id(&self, _id: &str) -> bool {
        false
    }
}

/// Vector stores: `Laravel\Ai\Stores`.
#[derive(Debug, Clone, Copy)]
pub struct Stores;

impl Stores {
    /// A store: `Stores::get()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider doesn't manage stores or the request fails.
    pub async fn get(store_id: &str, provider: Option<&str>) -> laravel::Result<Store> {
        get_store(&store_provider(provider)?, store_id).await
    }

    /// Creates a store: `Stores::create()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider doesn't manage stores or a request fails.
    pub async fn create(
        name: &str,
        description: Option<&str>,
        file_ids: Vec<String>,
        expires_when_idle_for: Option<Duration>,
        provider: Option<&str>,
    ) -> laravel::Result<Store> {
        let provider = store_provider(provider)?;
        let invocation_id = laravel::str::uuid7().to_string();
        let creation = StoreCreation {
            name: name.to_owned(),
            description: description.map(str::to_owned),
            file_ids,
            expires_when_idle_for,
        };
        if Self::is_faked() {
            with_fakes(|fakes| fakes.creations.push(creation.clone()));
        }
        events::dispatch(events::CreatingStore {
            invocation_id: invocation_id.clone(),
            provider: provider.name().to_owned(),
            creation: creation.clone(),
        })
        .await?;
        match create_store(&provider, &creation).await {
            Ok(store) => {
                events::dispatch(events::StoreCreated {
                    invocation_id,
                    provider: provider.name().to_owned(),
                    creation,
                    store: store.clone(),
                })
                .await?;
                Ok(store)
            }
            Err(error) => {
                events::dispatch(events::CreatingStoreFailed {
                    invocation_id,
                    provider: provider.name().to_owned(),
                    creation,
                    error: error.to_string(),
                })
                .await?;
                Err(error)
            }
        }
    }

    /// Deletes a store: `Stores::delete()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider doesn't manage stores or the request fails.
    pub async fn delete(store_id: &str, provider: Option<&str>) -> laravel::Result<bool> {
        delete_store(&store_provider(provider)?, store_id).await
    }

    /// Fakes the stores of the running application, and their files unless `files` is false;
    /// `get` answers with `responses` in order, then with fake ones: `Stores::fake()`.
    pub fn fake<T: Into<FakeStoreResponse>>(responses: impl IntoIterator<Item = T>, files: bool) -> StoresFake {
        Self::fake_with(Responses::List(responses.into_iter().map(Into::into).collect()), files)
    }

    /// Fakes the stores, `get` answered by `respond`.
    pub fn fake_using(
        respond: impl Fn(&str) -> Option<FakeStoreResponse> + Send + Sync + 'static,
        files: bool,
    ) -> StoresFake {
        Self::fake_with(Responses::Using(Arc::new(respond)), files)
    }

    fn fake_with(responses: Responses, files: bool) -> StoresFake {
        if files {
            let _ = Files::fake(Vec::<String>::new());
        }
        with_fakes(|fakes| {
            fakes.gateway = Some(FakeGateway {
                responses,
                index: 0,
                prevent_stray: false,
                documents: BTreeMap::new(),
            });
        });
        StoresFake
    }

    /// The ID a faked store gets: `fake_store_` and the MD5 of `for`: `Stores::fakeId()`.
    pub fn fake_id(of: &str) -> String {
        use md5::Digest;
        let digest = md5::Md5::digest(of.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("fake_store_{hex}")
    }

    /// Whether stores are faked: `isFaked()`.
    pub fn is_faked() -> bool {
        laravel::context::Context::current().is_some() && with_fakes(|fakes| fakes.gateway.is_some())
    }

    /// Asserts a store was created, by name or test: `assertCreated()`.
    ///
    /// # Panics
    ///
    /// Panics when none was.
    #[track_caller]
    pub fn assert_created(store: impl StoreMatcher) {
        assert!(
            with_fakes(|fakes| fakes.creations.iter().any(|creation| store.matches_creation(creation))),
            "An expected store creation was not recorded."
        );
    }

    /// `assertNotCreated()`.
    ///
    /// # Panics
    ///
    /// Panics when one was.
    #[track_caller]
    pub fn assert_not_created(store: impl StoreMatcher) {
        assert!(
            !with_fakes(|fakes| fakes.creations.iter().any(|creation| store.matches_creation(creation))),
            "An unexpected store creation was recorded."
        );
    }

    /// `assertNothingCreated()`.
    ///
    /// # Panics
    ///
    /// Panics when something was.
    #[track_caller]
    pub fn assert_nothing_created() {
        assert!(
            with_fakes(|fakes| fakes.creations.is_empty()),
            "Unexpected store creations were recorded."
        );
    }

    /// Asserts a store was deleted, by ID or test: `assertDeleted()`.
    ///
    /// # Panics
    ///
    /// Panics when none was.
    #[track_caller]
    pub fn assert_deleted(store: impl crate::stored_files::FileIdMatcher) {
        assert!(
            with_fakes(|fakes| fakes.deletions.iter().any(|id| store.matches(id))),
            "An expected store deletion was not recorded."
        );
    }

    /// `assertNotDeleted()`.
    ///
    /// # Panics
    ///
    /// Panics when one was.
    #[track_caller]
    pub fn assert_not_deleted(store: impl crate::stored_files::FileIdMatcher) {
        assert!(
            !with_fakes(|fakes| fakes.deletions.iter().any(|id| store.matches(id))),
            "An unexpected store deletion was recorded."
        );
    }

    /// `assertNothingDeleted()`.
    ///
    /// # Panics
    ///
    /// Panics when something was.
    #[track_caller]
    pub fn assert_nothing_deleted() {
        assert!(
            with_fakes(|fakes| fakes.deletions.is_empty()),
            "Unexpected store deletions were recorded."
        );
    }
}

// ---------------------------------------------------------------------------------------------
// `ManagesStores` and the gateways
// ---------------------------------------------------------------------------------------------

fn faked() -> bool {
    Stores::is_faked()
}

fn store_provider(name: Option<&str>) -> laravel::Result<Provider> {
    let config = config::current();
    let name = name.map_or_else(|| config.default.clone(), str::to_owned);
    let provider = Provider::named(&config, &name);
    if matches!(provider.driver(), "openai" | "azure" | "gemini") {
        Ok(provider)
    } else {
        Err(AiError::Unsupported(format!(
            "Provider [{name}] does not support store management in this release of laravel-ai."
        ))
        .into())
    }
}

fn gemini_base(provider: &Provider) -> String {
    provider
        .config()
        .url
        .clone()
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn openai(provider: &Provider) -> laravel::http::client::PendingRequest {
    crate::gateway::openai::request(provider, 60)
}

fn gemini(provider: &Provider) -> laravel::http::client::PendingRequest {
    crate::gateway::gemini::request(provider, 60)
}

fn chop<'a>(id: &'a str, prefix: &str) -> &'a str {
    id.strip_prefix(prefix).unwrap_or(id)
}

fn gemini_store_id(id: &str) -> laravel::Result<String> {
    Ok(format!(
        "fileSearchStores/{}",
        resource_id(chop(id, "fileSearchStores/"))?
    ))
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

async fn get_store(provider: &Provider, store_id: &str) -> laravel::Result<Store> {
    if faked() {
        return fake_get(provider, store_id);
    }
    match provider.driver() {
        "gemini" => {
            let id = gemini_store_id(store_id)?;
            let url = format!("{}/{id}", gemini_base(provider));
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                gemini(provider).get(url.clone())
            })
            .await?;
            let data = json_body(&response)?;
            Ok(Store {
                provider: provider.clone(),
                id: data["name"].as_str().unwrap_or_default().to_owned(),
                name: data["displayName"].as_str().map(str::to_owned),
                file_counts: StoreFileCounts {
                    completed: count(&data["activeDocumentsCount"]),
                    pending: count(&data["pendingDocumentsCount"]),
                    failed: count(&data["failedDocumentsCount"]),
                },
                ready: true,
            })
        }
        _ => {
            let id = resource_id(store_id)?;
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                openai(provider).get(format!("vector_stores/{id}"))
            })
            .await?;
            let data = json_body(&response)?;
            Ok(Store {
                provider: provider.clone(),
                id: data["id"].as_str().unwrap_or_default().to_owned(),
                name: data["name"].as_str().map(str::to_owned),
                file_counts: StoreFileCounts {
                    completed: count(&data["file_counts"]["completed"]),
                    pending: count(&data["file_counts"]["in_progress"]),
                    failed: count(&data["file_counts"]["failed"]),
                },
                ready: data["status"] == "completed",
            })
        }
    }
}

fn fake_get(provider: &Provider, store_id: &str) -> laravel::Result<Store> {
    let (response, prevent) = with_fakes(|fakes| {
        let Some(gateway) = fakes.gateway.as_mut() else {
            return (None, false);
        };
        let response = match &gateway.responses {
            Responses::List(list) => list.get(gateway.index).cloned(),
            Responses::Using(respond) => respond(store_id),
        };
        gateway.index += 1;
        (response, gateway.prevent_stray)
    });
    let mut response = response;
    while let Some(FakeStoreResponse::Using(respond)) = response {
        response = respond(store_id);
    }
    let fake = |name: &str| Store {
        provider: provider.clone(),
        id: store_id.to_owned(),
        name: Some(name.to_owned()),
        file_counts: StoreFileCounts::default(),
        ready: true,
    };
    match response {
        Some(FakeStoreResponse::Store(store)) => Ok(*store),
        Some(FakeStoreResponse::Name(name)) => Ok(fake(&name)),
        Some(FakeStoreResponse::Using(_)) => unreachable!("functions are called above"),
        None if prevent => {
            Err(AiError::Unsupported("Attempted store retrieval without a fake response.".into()).into())
        }
        None => Ok(fake("fake-store")),
    }
}

async fn create_store(provider: &Provider, creation: &StoreCreation) -> laravel::Result<Store> {
    if faked() {
        return Ok(Store {
            provider: provider.clone(),
            id: Stores::fake_id(&creation.name),
            name: Some(creation.name.clone()),
            file_counts: StoreFileCounts::default(),
            ready: true,
        });
    }
    match provider.driver() {
        "gemini" => {
            let url = format!("{}/fileSearchStores", gemini_base(provider));
            let body = json!({ "displayName": creation.name });
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                gemini(provider).post(url.clone()).json(&body)
            })
            .await?;
            let store = get_store(provider, json_body(&response)?["name"].as_str().unwrap_or_default()).await?;
            for file_id in &creation.file_ids {
                gateway_add_file(provider, &store.id, file_id, &Map::new()).await?;
            }
            Ok(store)
        }
        _ => {
            let mut body = Map::new();
            body.insert("name".into(), json!(creation.name));
            if let Some(description) = creation.description.as_deref().filter(|text| !text.trim().is_empty()) {
                body.insert("metadata".into(), json!({ "description": description }));
            }
            if !creation.file_ids.is_empty() {
                body.insert("file_ids".into(), json!(creation.file_ids));
            }
            if let Some(idle) = creation.expires_when_idle_for {
                body.insert(
                    "expires_after".into(),
                    json!({ "anchor": "last_active_at", "days": (idle.as_secs() / 86_400).max(1) }),
                );
            }
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                openai(provider).post("vector_stores").json(&body)
            })
            .await?;
            get_store(provider, json_body(&response)?["id"].as_str().unwrap_or_default()).await
        }
    }
}

/// `ManagesStores::addFileToStore()`.
async fn add_file(
    provider: &Provider,
    store_id: &str,
    file_id: &str,
    metadata: Map<String, Value>,
) -> laravel::Result<String> {
    let invocation_id = laravel::str::uuid7().to_string();
    events::dispatch(events::AddingFileToStore {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        store_id: store_id.to_owned(),
        file_id: file_id.to_owned(),
    })
    .await?;
    match gateway_add_file(provider, store_id, file_id, &metadata).await {
        Ok(document_id) => {
            events::dispatch(events::FileAddedToStore {
                invocation_id,
                provider: provider.name().to_owned(),
                store_id: store_id.to_owned(),
                file_id: file_id.to_owned(),
                document_id: document_id.clone(),
            })
            .await?;
            Ok(document_id)
        }
        Err(error) => {
            events::dispatch(events::AddingFileToStoreFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                store_id: store_id.to_owned(),
                file_id: file_id.to_owned(),
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

async fn gateway_add_file(
    provider: &Provider,
    store_id: &str,
    file_id: &str,
    metadata: &Map<String, Value>,
) -> laravel::Result<String> {
    if faked() {
        with_fakes(|fakes| {
            if let Some(gateway) = &mut fakes.gateway {
                gateway.documents.entry(store_id.to_owned()).or_default().insert(
                    file_id.to_owned(),
                    StoreDocument {
                        id: file_id.to_owned(),
                        file_id: Some(file_id.to_owned()),
                        status: Some(StoreDocumentStatus::Completed),
                        metadata: metadata.clone(),
                    },
                );
            }
        });
        return Ok(file_id.to_owned());
    }
    match provider.driver() {
        "gemini" => {
            let store = gemini_store_id(store_id)?;
            let file = format!("files/{}", resource_id(chop(file_id, "files/"))?);
            let base = gemini_base(provider);
            let mut body = Map::new();
            body.insert("fileName".into(), json!(file));
            if !metadata.is_empty() {
                let formatted: Vec<Value> = metadata
                    .iter()
                    .map(|(key, value)| match value {
                        Value::Number(_) => json!({ "key": key, "numericValue": value }),
                        Value::String(text) if text.parse::<f64>().is_ok() => {
                            json!({ "key": key, "numericValue": value })
                        }
                        Value::Array(values) => json!({ "key": key, "stringListValue": { "values": values } }),
                        Value::String(text) => json!({ "key": key, "stringValue": text }),
                        Value::Bool(true) => json!({ "key": key, "stringValue": "1" }),
                        Value::Bool(false) | Value::Null => json!({ "key": key, "stringValue": "" }),
                        other => json!({ "key": key, "stringValue": other.to_string() }),
                    })
                    .collect();
                body.insert("customMetadata".into(), Value::Array(formatted));
            }
            let url = format!("{base}/{store}:importFile");
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                gemini(provider).post(url.clone()).json(&body)
            })
            .await?;
            let mut operation = json_body(&response)?;
            let name = operation["name"].as_str().unwrap_or_default().to_owned();
            let mut attempt = 0;
            while !operation["done"].as_bool().unwrap_or(false) {
                if attempt >= 60 {
                    return Err(laravel::Error::msg(
                        "Gemini Error: [timeout] File import operation did not complete.",
                    ));
                }
                attempt += 1;
                laravel::task::sleep(Duration::from_secs(5)).await;
                let url = format!("{base}/{name}");
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    gemini(provider).get(url.clone())
                })
                .await?;
                operation = json_body(&response)?;
            }
            if !operation["error"].is_null() {
                return Err(laravel::Error::msg(format!(
                    "Gemini Error: [{}] {}",
                    value_text(&operation["error"]["code"], "unknown"),
                    value_text(&operation["error"]["message"], "Unknown Gemini error.")
                )));
            }
            let document = operation["response"]["documentName"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    laravel::Error::msg(
                        "Gemini Error: [invalid_response] File import completed without a document name.",
                    )
                })?;
            Ok(document.rsplit('/').next().unwrap_or(document).to_owned())
        }
        _ => {
            let id = resource_id(store_id)?;
            let mut body = Map::new();
            body.insert("file_id".into(), json!(file_id));
            if !metadata.is_empty() {
                body.insert("attributes".into(), Value::Object(metadata.clone()));
            }
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                openai(provider).post(format!("vector_stores/{id}/files")).json(&body)
            })
            .await?;
            Ok(json_body(&response)?["id"].as_str().unwrap_or_default().to_owned())
        }
    }
}

fn value_text(value: &Value, default: &str) -> String {
    match value {
        Value::Null => default.to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn list_files(
    provider: Provider,
    store_id: String,
) -> impl Stream<Item = laravel::Result<StoreDocument>> + Send + 'static {
    async_stream::try_stream! {
        if faked() {
            let documents: Vec<StoreDocument> = with_fakes(|fakes| {
                fakes
                    .gateway
                    .as_ref()
                    .and_then(|gateway| gateway.documents.get(&store_id))
                    .map(|documents| documents.values().cloned().collect())
                    .unwrap_or_default()
            });
            for document in documents {
                yield document;
            }
            return;
        }
        if provider.driver() == "gemini" {
            let store = gemini_store_id(&store_id)?;
            let url = format!("{}/{store}/documents", gemini_base(&provider));
            let mut page_token: Option<String> = None;
            loop {
                let mut query = vec![("pageSize".to_owned(), "20".to_owned())];
                if let Some(token) = &page_token {
                    query.push(("pageToken".to_owned(), token.clone()));
                }
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || gemini(&provider).get(url.clone()).query(query.clone())).await?;
                let data = json_body(&response)?;
                for document in data["documents"].as_array().cloned().unwrap_or_default() {
                    let name = document["name"].as_str().unwrap_or_default();
                    let mut metadata = Map::new();
                    for entry in document["customMetadata"].as_array().cloned().unwrap_or_default() {
                        let value = if !entry["numericValue"].is_null() {
                            entry["numericValue"].clone()
                        } else if !entry["stringListValue"].is_null() {
                            entry["stringListValue"]["values"].clone()
                        } else {
                            entry["stringValue"].clone()
                        };
                        metadata.insert(entry["key"].as_str().unwrap_or_default().to_owned(), value);
                    }
                    yield StoreDocument {
                        id: name.rsplit('/').next().unwrap_or(name).to_owned(),
                        file_id: None,
                        status: match document["state"].as_str() {
                            Some("STATE_ACTIVE") => Some(StoreDocumentStatus::Completed),
                            Some("STATE_PENDING") => Some(StoreDocumentStatus::Pending),
                            Some("STATE_FAILED") => Some(StoreDocumentStatus::Failed),
                            _ => None,
                        },
                        metadata,
                    };
                }
                page_token = data["nextPageToken"].as_str().filter(|token| !token.is_empty()).map(str::to_owned);
                if page_token.is_none() {
                    break;
                }
            }
        } else {
            let id = resource_id(&store_id)?;
            let mut after: Option<String> = None;
            loop {
                let mut query = vec![("limit".to_owned(), "100".to_owned())];
                if let Some(after) = &after {
                    query.push(("after".to_owned(), after.clone()));
                }
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    openai(&provider).get(format!("vector_stores/{id}/files")).query(query.clone())
                })
                .await?;
                let data = json_body(&response)?;
                for file in data["data"].as_array().cloned().unwrap_or_default() {
                    let id = file["id"].as_str().unwrap_or_default().to_owned();
                    yield StoreDocument {
                        file_id: Some(id.clone()),
                        id,
                        status: match file["status"].as_str() {
                            Some("completed") => Some(StoreDocumentStatus::Completed),
                            Some("in_progress") => Some(StoreDocumentStatus::Pending),
                            Some("failed" | "cancelled") => Some(StoreDocumentStatus::Failed),
                            _ => None,
                        },
                        metadata: file["attributes"].as_object().cloned().unwrap_or_default(),
                    };
                }
                after = data["last_id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
                if data["has_more"] != true || after.is_none() {
                    break;
                }
            }
        }
    }
}

/// `ManagesStores::removeFileFromStore()`.
async fn remove_file(provider: &Provider, store_id: &str, document_id: &str) -> laravel::Result<bool> {
    let invocation_id = laravel::str::uuid7().to_string();
    if faked() {
        with_fakes(|fakes| fakes.removals.push((store_id.to_owned(), document_id.to_owned())));
    }
    events::dispatch(events::RemovingFileFromStore {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        store_id: store_id.to_owned(),
        document_id: document_id.to_owned(),
    })
    .await?;
    let result: laravel::Result<bool> = async {
        if faked() {
            with_fakes(|fakes| {
                if let Some(documents) = fakes
                    .gateway
                    .as_mut()
                    .and_then(|gateway| gateway.documents.get_mut(store_id))
                {
                    documents.remove(document_id);
                }
            });
            return Ok(true);
        }
        match provider.driver() {
            "gemini" => {
                let store = gemini_store_id(store_id)?;
                let mut document = document_id;
                for prefix in [
                    format!("{store}/documents/"),
                    "documents/".to_owned(),
                    "files/".to_owned(),
                ] {
                    if let Some(rest) = document.strip_prefix(prefix.as_str()) {
                        document = rest;
                        break;
                    }
                }
                let url = format!(
                    "{}/{store}/documents/{}?force=true",
                    gemini_base(provider),
                    resource_id(document)?
                );
                send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    gemini(provider).delete(url.clone())
                })
                .await?;
                Ok(true)
            }
            _ => {
                let store = resource_id(store_id)?;
                let document = resource_id(document_id)?;
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    openai(provider).delete(format!("vector_stores/{store}/files/{document}"))
                })
                .await?;
                Ok(json_body(&response)?["deleted"].as_bool().unwrap_or(false))
            }
        }
    }
    .await;
    match result {
        Ok(removed) => {
            events::dispatch(events::FileRemovedFromStore {
                invocation_id,
                provider: provider.name().to_owned(),
                store_id: store_id.to_owned(),
                document_id: document_id.to_owned(),
            })
            .await?;
            Ok(removed)
        }
        Err(error) => {
            events::dispatch(events::RemovingFileFromStoreFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                store_id: store_id.to_owned(),
                document_id: document_id.to_owned(),
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

/// `ManagesStores::deleteStore()`.
async fn delete_store(provider: &Provider, store_id: &str) -> laravel::Result<bool> {
    let invocation_id = laravel::str::uuid7().to_string();
    let deleted = if faked() {
        with_fakes(|fakes| {
            fakes.deletions.push(store_id.to_owned());
            if let Some(gateway) = &mut fakes.gateway {
                gateway.documents.remove(store_id);
            }
        });
        true
    } else {
        match provider.driver() {
            "gemini" => {
                let url = format!("{}/{}?force=true", gemini_base(provider), gemini_store_id(store_id)?);
                send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    gemini(provider).delete(url.clone())
                })
                .await?;
                true
            }
            _ => {
                let id = resource_id(store_id)?;
                let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                    openai(provider).delete(format!("vector_stores/{id}"))
                })
                .await?;
                json_body(&response)?["deleted"].as_bool().unwrap_or(false)
            }
        }
    };
    events::dispatch(events::StoreDeleted {
        invocation_id,
        provider: provider.name().to_owned(),
        store_id: store_id.to_owned(),
    })
    .await?;
    Ok(deleted)
}
