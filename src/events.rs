//! Laravel AI's events: `Laravel\Ai\Events`.

use laravel::event::Event;
use serde_json::{Map, Value};

use crate::embeddings::EmbeddingsResponse;
use crate::media::{
    AudioPrompt, AudioResponse, ImagePrompt, ImageResponse, TranscriptionPrompt, TranscriptionResponse,
};
use crate::responses::AgentResponse;

/// What an agent was prompted with: `Laravel\Ai\Prompts\AgentPrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPrompt {
    /// The agent's type name.
    pub agent: String,
    /// The prompt.
    pub prompt: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The invocation whose tool prompted this agent: `$parentInvocationId`.
    pub parent_invocation_id: Option<String>,
    /// The tool invocation that prompted this agent: `$parentToolInvocationId`.
    pub parent_tool_invocation_id: Option<String>,
}

impl AgentPrompt {
    /// Whether the prompt contains `text`: `contains`.
    #[must_use]
    pub fn contains(&self, text: &str) -> bool {
        self.prompt.contains(text)
    }
}

/// An agent is about to be prompted: `PromptingAgent`.
#[derive(Debug, Clone, Event)]
pub struct PromptingAgent {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The prompt.
    pub prompt: AgentPrompt,
}

/// An agent answered: `AgentPrompted`.
#[derive(Debug, Clone, Event)]
pub struct AgentPrompted {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The prompt.
    pub prompt: AgentPrompt,
    /// The answer.
    pub response: AgentResponse,
}

/// An agent is about to stream its answer: `StreamingAgent`.
#[derive(Debug, Clone, Event)]
pub struct StreamingAgent {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The prompt.
    pub prompt: AgentPrompt,
}

/// An agent streamed its answer: `AgentStreamed`.
#[derive(Debug, Clone, Event)]
pub struct AgentStreamed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The prompt.
    pub prompt: AgentPrompt,
    /// The whole streamed answer.
    pub response: crate::stream::StreamedAgentResponse,
}

/// An agent's provider failed and the next one is prompted: `AgentFailedOver`.
#[derive(Debug, Clone, Event)]
pub struct AgentFailedOver {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The agent's type name.
    pub agent: String,
    /// The provider that failed.
    pub provider: String,
    /// Its model.
    pub model: String,
    /// The error's message.
    pub error: String,
}

/// A tool is about to run: `InvokingTool`.
#[derive(Debug, Clone, Event)]
pub struct InvokingTool {
    /// The agent invocation's ID.
    pub invocation_id: String,
    /// The tool invocation's ID.
    pub tool_invocation_id: String,
    /// The agent's type name.
    pub agent: String,
    /// The tool's name.
    pub tool: String,
    /// The arguments.
    pub arguments: Map<String, Value>,
}

/// A tool ran: `ToolInvoked`.
#[derive(Debug, Clone, Event)]
pub struct ToolInvoked {
    /// The agent invocation's ID.
    pub invocation_id: String,
    /// The tool invocation's ID.
    pub tool_invocation_id: String,
    /// The agent's type name.
    pub agent: String,
    /// The tool's name.
    pub tool: String,
    /// The arguments.
    pub arguments: Map<String, Value>,
    /// The result.
    pub result: Value,
    /// How long it took, in milliseconds.
    pub time: f64,
}

/// The agent's run failed for good, with no provider left to fail over to: `AgentFailed`.
#[derive(Debug, Clone, Event)]
pub struct AgentFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The prompt.
    pub prompt: AgentPrompt,
    /// The error's message.
    pub error: String,
}

/// The run paused for the user to approve tool calls: `ToolApprovalRequested`.
#[derive(Debug, Clone, Event)]
pub struct ToolApprovalRequested {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The agent's type name.
    pub agent: String,
    /// The calls waiting for approval.
    pub pending_approvals: Vec<crate::approvals::PendingApproval>,
    /// The remembered conversation's ID.
    pub conversation_id: Option<String>,
    /// The conversation's participant.
    pub conversation_user: Option<crate::conversations::Participant>,
}

/// The user's approval decisions ran: `ToolApprovalResolved`.
#[derive(Debug, Clone, Event)]
pub struct ToolApprovalResolved {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The agent's type name.
    pub agent: String,
    /// The results of the approved, edited and rejected calls.
    pub tool_results: Vec<crate::data::ToolResult>,
    /// The remembered conversation's ID.
    pub conversation_id: Option<String>,
    /// The conversation's participant.
    pub conversation_user: Option<crate::conversations::Participant>,
}

/// A tool's handler failed: `ToolFailed`.
#[derive(Debug, Clone, Event)]
pub struct ToolFailed {
    /// The agent invocation's ID.
    pub invocation_id: String,
    /// The tool invocation's ID.
    pub tool_invocation_id: String,
    /// The agent's type name.
    pub agent: String,
    /// The tool's name.
    pub tool: String,
    /// The arguments.
    pub arguments: Map<String, Value>,
    /// The error's message.
    pub error: String,
    /// How long it ran, in milliseconds.
    pub time: f64,
}

/// What embeddings were requested for: `Laravel\Ai\Prompts\EmbeddingsPrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingsPrompt {
    /// The inputs.
    pub inputs: Vec<crate::embeddings::EmbeddingInput>,
    /// The dimensions.
    pub dimensions: u32,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The provider options.
    pub provider_options: Map<String, Value>,
}

impl EmbeddingsPrompt {
    /// Whether a text input contains `text`: `contains`.
    #[must_use]
    pub fn contains(&self, text: &str) -> bool {
        self.inputs
            .iter()
            .any(|input| input.text().is_some_and(|input| input.contains(text)))
    }

    /// The number of inputs: `count()`.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inputs.len()
    }

    /// Whether there are no inputs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty()
    }
}

/// Embeddings are about to be generated: `GeneratingEmbeddings`.
#[derive(Debug, Clone, Event)]
pub struct GeneratingEmbeddings {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: EmbeddingsPrompt,
}

/// Embeddings were generated: `EmbeddingsGenerated`.
#[derive(Debug, Clone, Event)]
pub struct EmbeddingsGenerated {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: EmbeddingsPrompt,
    /// The embeddings.
    pub response: EmbeddingsResponse,
}

/// Generating embeddings failed: `EmbeddingsFailed`.
#[derive(Debug, Clone, Event)]
pub struct EmbeddingsFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: EmbeddingsPrompt,
    /// The error's message.
    pub error: String,
}

/// A provider is about to generate an image: `GeneratingImage`.
#[derive(Debug, Clone, Event)]
pub struct GeneratingImage {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: ImagePrompt,
}

/// A provider generated an image: `ImageGenerated`.
#[derive(Debug, Clone, Event)]
pub struct ImageGenerated {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: ImagePrompt,
    /// The response.
    pub response: ImageResponse,
}

/// A provider failed to generate an image: `ImageFailed`.
#[derive(Debug, Clone, Event)]
pub struct ImageFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: ImagePrompt,
    /// The error's message.
    pub error: String,
}

/// A provider is about to generate audio: `GeneratingAudio`.
#[derive(Debug, Clone, Event)]
pub struct GeneratingAudio {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: AudioPrompt,
}

/// A provider generated audio: `AudioGenerated`.
#[derive(Debug, Clone, Event)]
pub struct AudioGenerated {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: AudioPrompt,
    /// The response.
    pub response: AudioResponse,
}

/// A provider failed to generate audio: `AudioFailed`.
#[derive(Debug, Clone, Event)]
pub struct AudioFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: AudioPrompt,
    /// The error's message.
    pub error: String,
}

/// A provider is about to generate a transcription: `GeneratingTranscription`.
#[derive(Debug, Clone, Event)]
pub struct GeneratingTranscription {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: TranscriptionPrompt,
}

/// A provider generated a transcription: `TranscriptionGenerated`.
#[derive(Debug, Clone, Event)]
pub struct TranscriptionGenerated {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: TranscriptionPrompt,
    /// The response.
    pub response: TranscriptionResponse,
}

/// A provider failed to generate a transcription: `TranscriptionFailed`.
#[derive(Debug, Clone, Event)]
pub struct TranscriptionFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: TranscriptionPrompt,
    /// The error's message.
    pub error: String,
}

/// A provider failed with a failoverable error and the next one is tried: `ProviderFailedOver`.
#[derive(Debug, Clone, Event)]
pub struct ProviderFailedOver {
    /// The provider that failed.
    pub provider: String,
    /// Its model.
    pub model: String,
    /// The error's message.
    pub error: String,
}

/// A file is about to be uploaded to a provider: `StoringFile`.
#[derive(Debug, Clone, Event)]
pub struct StoringFile {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The file.
    pub file: crate::files::File,
}

/// A file was uploaded to a provider: `FileStored`.
#[derive(Debug, Clone, Event)]
pub struct FileStored {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The file.
    pub file: crate::files::File,
    /// The provider's answer.
    pub response: crate::stored_files::StoredFileResponse,
}

/// Uploading a file to a provider failed: `StoringFileFailed`.
#[derive(Debug, Clone, Event)]
pub struct StoringFileFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The file.
    pub file: crate::files::File,
    /// The error's message.
    pub error: String,
}

/// A file was deleted from a provider: `FileDeleted`.
#[derive(Debug, Clone, Event)]
pub struct FileDeleted {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The file's ID.
    pub file_id: String,
}

/// A store is about to be created: `CreatingStore`.
#[derive(Debug, Clone, Event)]
pub struct CreatingStore {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's name, description, files and expiry.
    pub creation: crate::stores::StoreCreation,
}

/// A store was created: `StoreCreated`.
#[derive(Debug, Clone, Event)]
pub struct StoreCreated {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's name, description, files and expiry.
    pub creation: crate::stores::StoreCreation,
    /// The store.
    pub store: crate::stores::Store,
}

/// Creating a store failed: `CreatingStoreFailed`.
#[derive(Debug, Clone, Event)]
pub struct CreatingStoreFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's name, description, files and expiry.
    pub creation: crate::stores::StoreCreation,
    /// The error's message.
    pub error: String,
}

/// A file is about to be added to a store: `AddingFileToStore`.
#[derive(Debug, Clone, Event)]
pub struct AddingFileToStore {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
    /// The file's ID.
    pub file_id: String,
}

/// A file was added to a store: `FileAddedToStore`.
#[derive(Debug, Clone, Event)]
pub struct FileAddedToStore {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
    /// The file's ID.
    pub file_id: String,
    /// The document's ID in the store.
    pub document_id: String,
}

/// Adding a file to a store failed: `AddingFileToStoreFailed`.
#[derive(Debug, Clone, Event)]
pub struct AddingFileToStoreFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
    /// The file's ID.
    pub file_id: String,
    /// The error's message.
    pub error: String,
}

/// A document is about to be removed from a store: `RemovingFileFromStore`.
#[derive(Debug, Clone, Event)]
pub struct RemovingFileFromStore {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
    /// The document's ID.
    pub document_id: String,
}

/// A document was removed from a store: `FileRemovedFromStore`.
#[derive(Debug, Clone, Event)]
pub struct FileRemovedFromStore {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
    /// The document's ID.
    pub document_id: String,
}

/// Removing a document from a store failed: `RemovingFileFromStoreFailed`.
#[derive(Debug, Clone, Event)]
pub struct RemovingFileFromStoreFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
    /// The document's ID.
    pub document_id: String,
    /// The error's message.
    pub error: String,
}

/// A store was deleted: `StoreDeleted`.
#[derive(Debug, Clone, Event)]
pub struct StoreDeleted {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The store's ID.
    pub store_id: String,
}

/// Documents are about to be reranked: `Reranking`.
#[derive(Debug, Clone, Event)]
pub struct Reranking {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: crate::reranking::RerankingPrompt,
}

/// Documents were reranked: `Reranked`.
#[derive(Debug, Clone, Event)]
pub struct Reranked {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: crate::reranking::RerankingPrompt,
    /// The response.
    pub response: crate::reranking::RerankingResponse,
}

/// Reranking failed: `RerankingFailed`.
#[derive(Debug, Clone, Event)]
pub struct RerankingFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: crate::reranking::RerankingPrompt,
    /// The error's message.
    pub error: String,
}

/// A state is about to be classified: `Classifying`.
#[derive(Debug, Clone, Event)]
pub struct Classifying {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: crate::classification::ClassificationPrompt,
}

/// A state was classified: `Classified`.
#[derive(Debug, Clone, Event)]
pub struct Classified {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: crate::classification::ClassificationPrompt,
    /// The answers.
    pub response: crate::classification::ClassificationResponse,
}

/// Classification failed: `ClassificationFailed`.
#[derive(Debug, Clone, Event)]
pub struct ClassificationFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The prompt.
    pub prompt: crate::classification::ClassificationPrompt,
    /// The error's message.
    pub error: String,
}

/// A generation step is about to be sent: `StartingStep`.
#[derive(Debug, Clone, Event)]
pub struct StartingStep {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The step's number, from 0.
    pub step_number: u32,
    /// The agent's type name.
    pub agent: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// Whether it's the last step the agent may take.
    pub is_final_step: bool,
    /// The messages sent.
    pub messages: Vec<crate::messages::Message>,
}

/// A generation step completed: `StepCompleted`.
#[derive(Debug, Clone, Event)]
pub struct StepCompleted {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The step's number.
    pub step_number: u32,
    /// The agent's type name.
    pub agent: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// Whether it was the last step the agent may take.
    pub is_final_step: bool,
    /// The provider's answer.
    pub response: crate::middleware::StepResponse,
    /// How long it took, in milliseconds.
    pub time: f64,
}

/// A generation step failed: `StepFailed`.
#[derive(Debug, Clone, Event)]
pub struct StepFailed {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The step's number.
    pub step_number: u32,
    /// The agent's type name.
    pub agent: String,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// Whether it was the last step the agent may take.
    pub is_final_step: bool,
    /// The error's message.
    pub error: String,
    /// How long it took, in milliseconds.
    pub time: f64,
    /// The usage reported before it failed.
    pub usage: Option<crate::data::TextUsage>,
}

/// Dispatches inside an application; outside one there are no listeners.
pub(crate) async fn dispatch<E: Send + Sync + 'static>(event: E) -> laravel::Result<()> {
    if laravel::context::Context::current().is_none() {
        return Ok(());
    }
    laravel::event::dispatch(event).await
}
