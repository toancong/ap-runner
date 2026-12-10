//! Agents, tools, structured output and embeddings for Laravel Rust: a port of
//! [Laravel AI](https://github.com/laravel/ai).
//!
//! See the [README](https://github.com/rivervo/laravel-ai) for the guide.

mod agent;
pub mod agent_user_interaction;
pub mod approvals;
pub mod broadcasting;
pub mod builtin_tools;
pub mod classification;
mod config;
pub mod console;
pub mod conversations;
pub mod data;
pub mod embeddings;
mod error;
pub mod events;
pub mod files;
mod gateway;
mod lab;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod media;
pub mod messages;
pub mod middleware;
pub mod prompt_cache;
mod provider;
pub mod provider_tools;
pub mod queued;
pub mod reranking;
mod responses;
pub mod schema;
pub mod skills;
pub mod stored_files;
pub mod stores;
pub mod stream;
pub mod support;
mod testing;
pub mod tool_choice;
pub mod tools;
pub mod untrusted_url;
pub mod vercel;

pub use crate::agent::{Agent, AgentFake, AgentInput, AnonymousAgent, PendingPrompt, agent, agent_name};
pub use crate::classification::Classification;
pub use crate::config::{AiConfig, ProviderConfig, RemoteFiles};
pub use crate::conversations::{ConversationState, Participant, RemembersConversations};
pub use crate::embeddings::{Embeddings, EmbeddingsFake, EmbeddingsResponse};
pub use crate::error::AiError;
pub use crate::lab::{Lab, Provider, Providers};
pub use crate::media::{Audio, Image, Transcription};
pub use crate::prompt_cache::{CacheInstructions, CacheToolDefinitions};
pub use crate::provider::AiServiceProvider;
pub use crate::reranking::Reranking;
pub use crate::responses::AgentResponse;
pub use crate::stored_files::Files;
pub use crate::stores::{Store, Stores};
pub use crate::stream::{StreamEvent, StreamEventKind, StreamableAgentResponse, StreamedAgentResponse};
pub use crate::testing::{AiState, FakeResponse};
pub use crate::tool_choice::ToolChoice;
pub use crate::tools::{Request, Tool, Tools};

#[doc(hidden)]
pub mod __private {
    pub use futures_util::future::BoxFuture;
    pub use inventory;
    pub use laravel::Result;
    pub use serde_json;

    pub use crate::broadcasting::{QueueableAgent, QueuedAgentPrompt};
}

/// Makes an agent queueable: [`PendingPrompt::queue`] and
/// [`PendingPrompt::broadcast_on_queue`] serialize it into the job, and the worker prompts the
/// agent it deserializes. The agent must implement `Serialize` and `Deserialize`, and
/// [`Agent::__queue_payload`] is implemented by the macro's companion trait.
///
/// ```ignore
/// #[derive(Serialize, Deserialize)]
/// struct SalesCoach;
///
/// impl Agent for SalesCoach {
///     fn instructions(&self) -> String { "You are a sales coach.".into() }
///     laravel_ai::queue_payload!();
/// }
///
/// laravel_ai::queueable!(SalesCoach);
/// ```
#[macro_export]
macro_rules! queueable {
    ($ty:ty) => {
        $crate::__private::inventory::submit! {
            $crate::__private::QueueableAgent {
                name: ::core::concat!(::core::module_path!(), "::", ::core::stringify!($ty)),
                run: |payload, prompt, channels| {
                    ::std::boxed::Box::pin(async move {
                        let agent: $ty = $crate::__private::serde_json::from_value(payload)?;
                        let mut pending = $crate::Agent::prompt(&agent, prompt.prompt);
                        if let ::core::option::Option::Some(provider) = prompt.provider {
                            pending = pending.provider(provider);
                        }
                        if let ::core::option::Option::Some(model) = prompt.model {
                            pending = pending.model(model);
                        }
                        let response: ::std::boxed::Box<dyn ::core::any::Any + ::core::marker::Send + ::core::marker::Sync> =
                            match channels {
                                ::core::option::Option::Some(channels) => {
                                    ::std::boxed::Box::new(pending.broadcast(channels).await?)
                                }
                                ::core::option::Option::None => ::std::boxed::Box::new(pending.await?),
                            };
                        ::core::result::Result::Ok(response)
                    })
                },
            }
        }
    };
}

/// Implements [`Agent::__queue_payload`] inside an `impl Agent` block, for an agent declared with
/// [`queueable!`].
#[macro_export]
macro_rules! queue_payload {
    () => {
        fn __queue_payload(
            &self,
        ) -> ::core::option::Option<$crate::__private::Result<(&'static str, $crate::__private::serde_json::Value)>> {
            ::core::option::Option::Some(
                $crate::__private::serde_json::to_value(self)
                    .map(|value| (::std::any::type_name::<Self>(), value))
                    .map_err(::core::convert::Into::into),
            )
        }
    };
}
