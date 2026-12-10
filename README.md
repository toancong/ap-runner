# Laravel AI for Laravel Rust

`laravel-ai` is a port of [Laravel AI](https://github.com/laravel/ai) to [Laravel Rust](https://crates.io/crates/laravel-rust). It lets you build agents that talk to AI providers: give them instructions, a conversation and tools, get text, structured output or a stream back, remember conversations, approve tool calls, fail over between providers, generate images, speech, transcriptions and embeddings, keep files and vector stores, rerank and classify, with fakes for testing.

> [!NOTE]
> This is a community port maintained by [Rivervo](https://github.com/rivervo). It is not an official Laravel package. It follows laravel/ai **v1.4.3**: the same configuration and environment variables, the same request formats for each provider, the same events, error messages and testing assertions, with Rust naming.

- [Installation](#installation)
- [Configuration](#configuration)
- [Agents](#agents)
- [Tools](#tools)
- [Structured output](#structured-output)
- [Anonymous agents](#anonymous-agents)
- [Streaming](#streaming)
- [Conversations](#conversations)
- [Tool approvals](#tool-approvals)
- [Queueing and broadcasting](#queueing-and-broadcasting)
- [Failover](#failover)
- [Controlling steps](#controlling-steps)
- [Provider tools](#provider-tools)
- [Built-in tools, skills and MCP](#built-in-tools-skills-and-mcp)
- [Chat interfaces](#chat-interfaces)
- [Embeddings](#embeddings)
- [Images, audio and transcription](#images-audio-and-transcription)
- [Files and vector stores](#files-and-vector-stores)
- [Reranking and classification](#reranking-and-classification)
- [String and collection helpers](#string-and-collection-helpers)
- [Console commands](#console-commands)
- [Events](#events)
- [Errors](#errors)
- [Testing](#testing)
- [Differences from PHP](#differences-from-php)
- [License](#license)

## Installation

Add the crate to your application:

```shell
cargo add laravel-ai
```

Register the service provider in `src/app.rs`:

```rust
use laravel_ai::AiServiceProvider;

Application::configure()
    .with_providers(|providers| {
        providers.add(AiServiceProvider);
    })
```

Then set the API key of each provider you use in `.env`:

```ini
OPENAI_API_KEY=
ANTHROPIC_API_KEY=
GEMINI_API_KEY=
```

## Configuration

The settings are those of `config/ai.php`, with the same environment variables. `ai.default` (`openai`) is the provider agents use, and `ai.default_for_embeddings` (`openai`) the one embeddings use.

Every provider of laravel/ai is here, with PHP's drivers, request formats and default models:

| Driver | Text | Other |
|---|---|---|
| `openai` | Responses API, with continuation between steps | images, speech, transcription, embeddings, files, vector stores, classification |
| `anthropic` | Messages API, with thinking and prompt caching | files |
| `gemini` | Interactions API | images, speech, transcription, embeddings, files, stores, classification |
| `azure` | Azure OpenAI deployments | images, speech, transcription, embeddings, files, stores |
| `bedrock` | Converse and ConverseStream (SigV4, bearer token or assumed role) | images, embeddings, reranking |
| `cohere` | Chat API v2 | embeddings, reranking |
| `deepseek`, `groq`, `mistral`, `openrouter` | Chat Completions | per provider: embeddings, images, speech, transcription, files, classification |
| `ollama` | `api/chat` | embeddings |
| `openai-compatible` | any Chat Completions API | embeddings, transcription, classification |
| `xai` | Responses API | images |
| `eleven`, `jina`, `voyageai`, `typesafe` | — | speech and transcription, embeddings and reranking, classification |

Override a provider's models, base URL or other options:

```rust
use laravel_ai::{AiConfig, ProviderConfig};

Application::configure()
    .with_config(|config, _| {
        let ai = config.section_mut::<AiConfig>();
        ai.default = "anthropic".into();
        ai.providers.insert(
            "openai".into(),
            ProviderConfig::new("openai")
                .key(std::env::var("OPENAI_API_KEY").unwrap_or_default())
                .option("models", serde_json::json!({ "text": { "default": "gpt-6-luna" } })),
        );
    })
```

## Agents

An agent is a type with instructions, the counterpart of a PHP class implementing `Agent` with `Promptable`:

```rust
use laravel_ai::Agent;

struct SalesCoach;

impl Agent for SalesCoach {
    fn instructions(&self) -> String {
        "You are a sales coach, analyzing transcripts and providing feedback.".into()
    }
}

let response = SalesCoach.prompt("Analyze this sales transcript...").await?;

println!("{}", response.text);
```

Choose the provider, model or timeout per prompt, as PHP's named arguments:

```rust
SalesCoach.prompt("...").provider("anthropic").model("claude-haiku-5-5").timeout(120).await?;
```

Or per agent, as PHP's attributes, by overriding the trait's methods:

| Method | PHP | Default |
|---|---|---|
| `provider()` | `#[Provider]` | `ai.default` |
| `model()` | `#[Model]` | the provider's default model |
| `timeout()` | `#[Timeout]` | 60 seconds |
| `max_steps()` | `#[MaxSteps]` | 1.5 × the tools, at most 25, or 5 without tools |
| `max_tokens()` | `#[MaxTokens]` | the provider's default (64,000 for Anthropic) |
| `temperature()` | `#[Temperature]` | the provider's default |

To continue a conversation, return its messages, as `Conversational::messages()`:

```rust
use laravel_ai::messages::Message;

fn messages(&self) -> Vec<Message> {
    vec![Message::user("Hello!"), Message::assistant("Hi! How can I help?")]
}
```

The `AgentResponse` has the final `text`, the summed `usage`, the provider and model in `meta`, and every step in `steps`, with `tool_calls()` and `tool_results()`.

## Tools

A tool is a type with a description, a schema for its arguments, and a handler:

```rust
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Request, Tool};

struct RandomNumberGenerator;

impl Tool for RandomNumberGenerator {
    fn description(&self) -> String {
        "This tool may be used to generate cryptographically secure random numbers.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let min = request.get("min").and_then(|min| min.as_i64()).unwrap_or(0);
        let max = request.get("max").and_then(|max| max.as_i64()).unwrap_or(100);
        Ok(rand::random_range(min..=max).to_string())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![
            ("min".into(), schema.integer().min(0).required()),
            ("max".into(), schema.integer().required()),
        ]
    }
}
```

Give the agent its tools, as `HasTools::tools()`:

```rust
fn tools(&self, tools: &mut Tools) {
    tools.add(RandomNumberGenerator);
}
```

The agent calls the tools the model asks for and sends the results back until the model answers, within the step budget. A tool's name is its type's name; override `name()` to change it. As in PHP, a tool that fails becomes `The tool call failed: ...` for the model, a call on the last step isn't run, and a call to a tool the agent doesn't have ends the run, unless the agent's `repair_tool_calls()` (`#[RepairToolCalls]`) tells the model which tools exist. Invalid input (`InvalidInput`) goes back to the model as the result, so it can correct its arguments.

`prompt(..).with_tools(|declared| ..)` replaces the tools for one prompt (`withTools()`), and `with_messages(..)` prompts with an ad-hoc history (`withMessages()`).

## Structured output

Return a schema to get structured output, as `HasStructuredOutput::schema()`. The response indexes into the result, as PHP's `StructuredAgentResponse` is an array:

```rust
impl Agent for Scorer {
    fn instructions(&self) -> String {
        "Score the sales transcript.".into()
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![
            ("feedback".into(), schema.string().required()),
            ("score".into(), schema.integer().min(1).max(10).required()),
        ])
    }
}

let response = Scorer.prompt("Analyze this sales transcript...").await?;
let score = &response["score"];
```

For Anthropic, constraints its native structured output rejects (such as `minimum` or `maxLength`) are moved into the field's description, as PHP's `AnthropicSchemaSanitizer` does.

## Anonymous agents

For a one-off prompt, use `agent()`, PHP's helper of the same name:

```rust
let response = laravel_ai::agent("You are an expert at software development.")
    .prompt("Tell me about Laravel")
    .await?;
```

## Streaming

`stream()` returns the answer as it's generated. Return it from a route for server-sent events, iterate it as a `Stream` of events, or `collect()` it:

```rust
route.get("/chat", async || SalesCoach.stream("Hello"));

let mut stream = SalesCoach.stream("Hello")?;
while let Some(event) = stream.next().await {
    println!("{}", event?.event_type());
}
```

The events are PHP's (`stream_start`, `text_delta`, `tool_call`, `tool_result`, `reasoning_delta`, `citation`, `stream_end`...). `using_vercel_data_protocol()` and `using_agent_user_interaction_protocol()` answer in the Vercel AI SDK's and AG-UI's protocols.

## Conversations

Keep a `ConversationState` in the agent and return it from `conversation()`, PHP's `RemembersConversations`. The conversation is stored in the `agent_conversations` and `agent_conversation_messages` tables, titled by `ConversationTitleAgent`:

```rust
let first = SalesCoach::default().for_user(&user).prompt("Hello!").await?;
let next = SalesCoach::default()
    .continue_conversation(first.conversation_id.as_deref().unwrap(), &user)
    .prompt("Tell me more.")
    .await?;
```

The store is `ConversationStore` (`DatabaseConversationStore` by default), with `paginate_conversation_messages` and `conversation_belongs_to`. Bind your own with `ConversationStoreBinding`.

## Tool approvals

A tool whose `needs_approval()` returns an `Approval` pauses the run: the response has `pending_approvals`, and a remembered conversation stores the paused turn. Resume it with the user's `Decisions` (approve, reject or edit each call):

```rust
let resumed = SalesCoach::default()
    .continue_conversation(&conversation_id, &user)
    .resume(Decisions::approve_all())
    .await?;
```

`ToolApprovalRequested` and `ToolApprovalResolved` are dispatched around it.

## Queueing and broadcasting

`prompt(..).queue()` runs the prompt on the queue (`InvokeAgent`), with `queued_then!` and `queued_catch!` callbacks, and `broadcast_on_queue(..)` broadcasts the streamed events on channels (`BroadcastAgent`). Images, speech, transcriptions and embeddings queue the same way.

## Failover

Give several providers, and a failoverable error (rate limited, overloaded, no credits, unreachable) tries the next one, dispatching `AgentFailedOver`:

```rust
SalesCoach.prompt("...").providers([("openai", None), ("anthropic", Some("claude-haiku-5-5".into()))]).await?;
```

Or return them from the agent's `providers()`. A stream fails over only until its first event reached the reader.

## Controlling steps

- `tool_choice()` (`#[ToolChoice]`): `ToolChoice::auto()`, `none()`, `required()` or `tool("Name")`, forced on the first step only.
- `middleware()`: `StepMiddleware` sees each `PendingStep` and may change its model, messages or tools, answer it, or `Stop` the run.
- `top_p()`, `strict()`, `provider_options(driver)`, `use_cheapest_model()` and `use_smartest_model()`: PHP's attributes and `HasProviderOptions`.
- `cache_instructions()` and `cache_tool_definitions()` (`#[CacheInstructions]`, `#[CacheToolDefinitions]`): prompt cache breakpoints for Anthropic, OpenRouter and Bedrock.
- `StartingStep`, `StepCompleted` and `StepFailed` are dispatched around each step.

## Provider tools

`tools.provider(..)` adds the tools a provider runs: `WebSearch`, `WebFetch`, `CodeExecution`, `FileSearch` and `ToolSearch` (which defers tools until the model searches for them). A provider without one leaves it out, as PHP does; a `ToolSearch` it doesn't support gives its tools directly.

## Built-in tools, skills and MCP

- `AgentTool` gives one agent to another as a tool (`tools.add_agent(..)`); the inner agent's prompt carries the parent invocation's IDs.
- `SimilaritySearch` searches embeddings, and `FileStorage` with its file tools reads and writes a storage disk.
- Skills (`skills()`, `Skill`, `LoadSkill`) load instructions from `SKILL.md` directories on demand.
- With the `mcp` feature, `McpServerTool` gives an agent a tool of your laravel-mcp server, and `McpTool` the tools of another MCP server, through laravel-mcp's client.

## Chat interfaces

`laravel_ai::vercel::Vercel::chat(..)` and `laravel_ai::agent_user_interaction::AgentUserInteraction::chat(..)` read a Vercel AI SDK or AG-UI request: the new message or the approval answers, and the history. Both are `AgentInput`:

```rust
let chat = Vercel::chat(&request.json::<Value>().await?);
SalesCoach.prompt_input(&chat)?.with_messages(chat.history()).stream()
```

`Vercel::to_ui_messages` and `AgentUserInteraction::to_client_state` turn stored messages back into the client's.

## Embeddings

```rust
use laravel_ai::Embeddings;

let response = Embeddings::for_inputs(["Napa Valley has great wine.", "Laravel is a PHP framework."])
    .dimensions(1536)
    .await?;

let first: Option<&Vec<f64>> = response.first();
```

`provider("gemini")`, `model(..)` and `timeout(..)` choose the rest, as `generate()`'s arguments. `cache(..)` caches embeddings in the cache store, inputs may be images and documents for multimodal models, and a model given without dimensions needs a provider that picks them.

## Images, audio and transcription

```rust
use laravel_ai::{Audio, Image, Transcription};

let image = Image::of("A lighthouse at dawn")?.await?;
let speech = Audio::of("Welcome back!")?.voice("alloy").await?;
let text = Transcription::of(laravel_ai::files::Audio::from_path("call.mp3")).await?;
```

## Files and vector stores

`Files` uploads documents and images to a provider, from a path, storage, an upload or content, and `Stores` creates vector stores for `FileSearch`, adds and removes their documents.

## Reranking and classification

`Reranking::of(documents)?.rerank("query")` orders documents by relevance (Cohere, Jina, Voyage AI, Bedrock, OpenRouter), and `Classification::of(text)?.question(..)` answers boolean, choice and score questions about a text (TypeSafe, OpenAI, Gemini, OpenRouter).

## String and collection helpers

PHP's `Str` and `Collection` macros are the `AiStr` and `AiCollection` traits:

```rust
use laravel_ai::support::{AiCollection, AiStr};

let summary = article.summarize(3).await?;
let spam = message.decide("Is this spam?").threshold(0.8).await?;
let vector = "Napa Valley has great wine.".to_embeddings().await?;
let ranked = posts.rerank(|post| post.body.clone(), "Rust frameworks").limit(3).await?;
```

## Console commands

`make:agent` (`--structured`), `make:tool` and `make:agent-middleware` write Rust files to `src/ai/agents`, `src/ai/tools` and `src/ai/middleware`, and `agent:chat` chats with an assistant in the terminal.

## Events

The package dispatches PHP's events:

- `PromptingAgent`, `AgentPrompted`, `StreamingAgent`, `AgentStreamed` and `AgentFailed`, around a prompt, and `AgentFailedOver` and `ProviderFailedOver` on failover;
- `StartingStep`, `StepCompleted` and `StepFailed`, around each step;
- `InvokingTool`, `ToolInvoked` and `ToolFailed`, around each tool call, and `ToolApprovalRequested` and `ToolApprovalResolved`;
- the events of images, audio, transcriptions, embeddings, files, stores, reranking and classification.

```rust
use laravel_ai::events::AgentPrompted;

#[listener]
pub async fn log_usage(event: Event<AgentPrompted>) -> laravel::Result<()> {
    tracing::info!("{} used {} tokens", event.prompt.agent, event.response.usage.total_tokens());
    Ok(())
}
```

## Errors

Failed requests become an `AiError` with PHP's messages: `Missing or invalid API key for AI provider [openai].`, `Application rate limited by AI provider [openai].`, `AI provider [openai] is overloaded.`, `AI provider [openai] has insufficient credits or quota.` and `Could not connect to AI provider [openai].` A provider's own message, such as OpenRouter's `OpenRouter Error: [429] ...`, is kept. `RateLimited`, `ProviderOverloaded`, `ProviderConnection` and `InsufficientCredits` are failoverable. A rate limited or overloaded provider that asks to wait at most ten seconds is retried once.

## Testing

Fake an agent so prompts get your answers and nothing is sent, as `Agent::fake()`:

```rust
use laravel_ai::Agent;

#[laravel::test]
async fn transcripts_are_analyzed(app: Application) -> laravel::Result<()> {
    let fake = SalesCoach::fake(["Close the deal."]);

    app.post("/transcripts/1/analyze").await.assert_ok();

    fake.assert_prompted(|prompt| prompt.contains("transcript"));
    fake.assert_prompted_times(1);
    Ok(())
}
```

After its answers run out, a fake answers `Fake response for prompt: ...`, or fake data matching a structured agent's schema. `fake_using(|prompt| ...)` answers with a closure. The assertions are PHP's: `assert_prompted`, `assert_prompted_with`, `assert_prompted_times`, `assert_not_prompted` and `assert_never_prompted`.

Fake embeddings with `Embeddings::fake()`, which returns random unit vectors, and assert with `assert_generated`, `assert_not_generated` and `assert_nothing_generated`. Images, audio, transcriptions, files, stores, reranking and classification have fakes and assertions of their own, as PHP's `Image::fake()` and the others.

Fakes belong to the test's application, so parallel tests don't see each other's. This package's own tests fake the providers' APIs with the framework's HTTP client fake:

```shell
cargo test --all-features
```

## Differences from PHP

- **Agents are traits**, and PHP's attributes (`#[Provider]`, `#[Model]`, `#[Timeout]`, `#[ToolChoice]`...) are trait methods.
- **Tool schemas and structured output use the package's `JsonSchema` builder**, the counterpart of `illuminate/json-schema`. It has no `anyOf` type, so `SchemaNormalizer` collapses `anyOf` as PHP's does without `AnyOfType`.
- **`Embeddings::for` is `for_inputs`**, because `for` is a Rust keyword. PHP's named arguments are builder methods.
- **Prompt input**: `prompt($decisions)` is `resume(decisions)`, `prompt($input)` is `prompt_input(&input)`, and `withMessages` and `withTools` are on the pending prompt instead of the agent.
- **Macros are traits**: `Str::summarize`, `decide`, `toEmbeddings`, `toAudio` and `Collection::decide` and `rerank` are `AiStr` and `AiCollection`; `rerank` and `decide` on a collection take a closure, not field names.
- **Stored messages** are `StoredMessage` (PHP's `ConversationMessage` model) and conversations keep no `provider_tool_calls` or replay blocks in their steps.
- **`ApprovalNotResumableException`** has no counterpart: every Rust agent has `messages()`, so a paused run can always resume from the history it's given.
- **Bedrock** has no `S3Document` attachments, no AWS SDK retries, and reads credentials from the environment and `~/.aws/credentials` only (no SSO, web identity, ECS or IMDS). The AWS SDK's error texts are reconstructed.
- **The AG-UI protocol** leaves out the stored message IDs on `RUN_FINISHED`.
- **Console commands** write Rust files; you add the `mod` line.

## License

Laravel AI for Laravel Rust is open-sourced software licensed under the [MIT license](LICENSE.md). Laravel AI is © Taylor Otwell.
