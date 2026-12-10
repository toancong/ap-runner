# Changelog

All notable changes to this package are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

## Unreleased

## 0.4.0 — 2026-12-09

- Requires laravel-rust 0.3 (`laravel-rust = "0.3"`; unified database API without sqlx). The conversation migrations take `laravel::db::Transaction` (was `AnyTransaction`); the table layout is unchanged. See the [laravel-rust upgrade guide](https://github.com/laravel/rust-framework/blob/v0.3.0/docs/upgrade.md) for the application side.
- The `mcp` feature requires laravel-mcp 0.4, its laravel-rust 0.3 release.

## 0.3.1 — 2026-12-04

- A conversation's messages keep the order they were saved in when two are saved in the same millisecond, such as a prompt and a quick reply: the database store gives messages version 7 UUIDs that keep increasing within a millisecond, as PHP's `Str::uuid7()` does, so ordering by `id` stays correct. The table layout is unchanged.

## 0.3.0 — 2026-12-04

- Requires laravel-rust 0.2 (`laravel-rust = "0.2"`): the provider declares its conversation migrations with `laravel::db::migrations!` at module level, as 0.2 requires. See the [laravel-rust upgrade guide](https://github.com/laravel/rust-framework/blob/v0.2.0/docs/upgrade.md) for the application side (sticky connections by default, `first_or_create` / `update_or_create` read from the writer).
- The `mcp` feature requires laravel-mcp 0.3, its laravel-rust 0.2 release.
- Dependencies: base64 0.23, md-5 0.11, sha2 0.11, rand 0.10.

## 0.2.0 — 2026-12-02

The rest of Laravel AI v1.4.3.

### Added

- Every provider: Azure OpenAI, Amazon Bedrock, Cohere, DeepSeek, ElevenLabs, Groq, Jina, Mistral, Ollama, OpenRouter, OpenAI-compatible APIs, TypeSafe, Voyage AI and xAI.
- Streaming with PHP's events, server-sent events, the Vercel AI SDK data stream protocol and the Agent User Interaction (AG-UI) protocol.
- Conversation memory (`RemembersConversations`, `ConversationStore`, `DatabaseConversationStore`, pagination and ownership checks), tool approvals with `Decisions`, provider failover, queued prompts and broadcasting.
- `ToolChoice`, continuation between OpenAI steps, step middleware, `#[RepairToolCalls]`, `#[CacheInstructions]` and `#[CacheToolDefinitions]`, and the step, tool, approval and failure events.
- Provider tools (web search, web fetch, code execution, file search, tool search), `AgentTool`, `SimilaritySearch`, file storage tools, skills, and MCP tools (`McpServerTool`, `McpTool`) behind the `mcp` feature.
- Images, speech, transcription, provider files, vector stores, reranking and classification, each with fakes; embedding caching, multimodal inputs and failover.
- Attachments in prompts, `AgentInput`, `with_messages`, `with_tools`, structured anonymous agents, the Vercel and AG-UI chat readers, `SummarizeAgent` and the `AiStr` and `AiCollection` helpers.
- The `make:agent`, `make:tool`, `make:agent-middleware` and `agent:chat` commands.

### Changed

- Tool calls resolve as in PHP: a call to a tool the agent doesn't have ends the run, a call on the last step isn't run, and a failing tool tells the model `The tool call failed: ...`.
- The failoverable `AiError` variants hold the full message, so a provider's own text is kept; `AiError::rate_limited(provider)` and the others build PHP's default messages.
- A provider that doesn't support a provider tool leaves it out instead of failing.
- Embeddings with a model and no dimensions fail unless the provider picks the dimensions.

## 0.1.0 — 2026-12-02

First release, porting the core of Laravel AI v1.4.3.
