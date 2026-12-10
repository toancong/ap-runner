//! Conversation memory: `RemembersConversations`, the `RememberConversation` middleware and
//! `DatabaseConversationStore`, over the `agent_conversations` and `agent_conversation_messages`
//! tables.

use std::sync::{Mutex, PoisonError};

use laravel::db::{self, Values, col};
use laravel::model::Model;
use serde_json::{Map, Value, json};

use crate::agent::Agent;
use crate::config;
use crate::data::{Meta, Step, TextUsage, ToolCall, ToolResult};
use crate::messages::Message;

/// Who a conversation belongs to: a model's morph class and key, as
/// `Conversation::participantType()` and `participantKey()` give them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    /// The morph class, such as `App\Models\User` or a morph map name.
    pub kind: String,
    /// The key.
    pub id: String,
}

impl Participant {
    /// A participant from its type and key.
    pub fn new(kind: impl Into<String>, id: impl ToString) -> Self {
        Self {
            kind: kind.into(),
            id: id.to_string(),
        }
    }

    /// The model as a participant: its morph class and key.
    pub fn model<M: Model>(model: &M) -> Self
    where
        M::Key: ToString,
    {
        Self::new(M::META.morph, M::META.key.get(model).to_string())
    }
}

/// The conversation an agent is in: the state `RemembersConversations` keeps on the agent. Put
/// one in the agent's struct and return it from [`Agent::conversation`].
#[derive(Debug, Default)]
pub struct ConversationState {
    id: Mutex<Option<String>>,
    participant: Mutex<Option<Participant>>,
}

impl Clone for ConversationState {
    fn clone(&self) -> Self {
        Self {
            id: Mutex::new(self.current()),
            participant: Mutex::new(self.participant()),
        }
    }
}

impl ConversationState {
    /// The conversation's ID: `currentConversation()`.
    pub fn current(&self) -> Option<String> {
        self.id.lock().expect("the conversation state").clone()
    }

    /// The participant: `conversationParticipant()`.
    pub fn participant(&self) -> Option<Participant> {
        self.participant.lock().expect("the conversation state").clone()
    }

    /// Starts a new conversation for the participant: `forParticipant()`.
    pub fn for_participant(&self, participant: Participant) {
        *self.id.lock().expect("the conversation state") = None;
        *self.participant.lock().expect("the conversation state") = Some(participant);
    }

    /// Continues a conversation: `continue($conversationId, as: $participant)`.
    pub fn continue_conversation(&self, conversation_id: impl Into<String>, participant: Option<Participant>) {
        *self.id.lock().expect("the conversation state") = Some(conversation_id.into());
        *self.participant.lock().expect("the conversation state") = participant;
    }

    fn set_id(&self, id: String) {
        *self.id.lock().expect("the conversation state") = Some(id);
    }
}

/// The methods of PHP's `RemembersConversations` trait, for an agent whose
/// [`Agent::conversation`] returns its state:
///
/// ```ignore
/// #[derive(Default)]
/// struct SalesCoach {
///     conversation: ConversationState,
/// }
///
/// impl Agent for SalesCoach {
///     fn instructions(&self) -> String { "You are a sales coach.".into() }
///     fn conversation(&self) -> Option<&ConversationState> { Some(&self.conversation) }
/// }
///
/// let response = SalesCoach::default().for_user(&user).prompt("Hello!").await?;
/// let next = SalesCoach::default().continue_conversation(&response.conversation_id.unwrap(), &user)
///     .prompt("Tell me more.").await?;
/// ```
pub trait RemembersConversations: Agent + Sized {
    /// The agent's state, or a panic naming the missing [`Agent::conversation`].
    fn conversation_state(&self) -> &ConversationState {
        self.conversation().unwrap_or_else(|| {
            panic!(
                "`{}` doesn't remember conversations: return its `ConversationState` from `Agent::conversation`",
                std::any::type_name::<Self>()
            )
        })
    }

    /// Starts a conversation for the participant: `forParticipant()`.
    #[must_use]
    fn for_participant(self, participant: Participant) -> Self {
        self.conversation_state().for_participant(participant);
        self
    }

    /// Starts a conversation for the user: `forUser()`.
    #[must_use]
    fn for_user<M: Model>(self, user: &M) -> Self
    where
        M::Key: ToString,
    {
        self.for_participant(Participant::model(user))
    }

    /// Continues a conversation as the user: `continue($conversationId, as: $user)`.
    #[must_use]
    fn continue_conversation<M: Model>(self, conversation_id: &str, user: &M) -> Self
    where
        M::Key: ToString,
    {
        self.conversation_state()
            .continue_conversation(conversation_id, Some(Participant::model(user)));
        self
    }

    /// Continues a conversation, or starts one when there is no ID: `continueOrStart()`.
    #[must_use]
    fn continue_or_start<M: Model>(self, conversation_id: Option<&str>, user: &M) -> Self
    where
        M::Key: ToString,
    {
        match conversation_id {
            Some(id) => self.continue_conversation(id, user),
            None => self.for_user(user),
        }
    }

    /// Continues the user's last conversation with this agent: `continueLastConversation()`.
    ///
    /// # Errors
    ///
    /// Fails when the conversations can't be read.
    fn continue_last_conversation<M: Model>(self, user: &M) -> impl Future<Output = laravel::Result<Self>> + Send
    where
        M::Key: ToString,
    {
        let participant = Participant::model(user);
        async move {
            let id = store()
                .await
                .latest_conversation_id(&participant, std::any::type_name::<Self>())
                .await?;
            let state = self.conversation_state();
            *state.participant.lock().expect("the conversation state") = Some(participant);
            *state.id.lock().expect("the conversation state") = id;
            Ok(self)
        }
    }

    /// The conversation's ID: `currentConversation()`.
    fn current_conversation(&self) -> Option<String> {
        self.conversation_state().current()
    }
}

impl<A: Agent + Sized> RemembersConversations for A {}

fn conversations() -> db::Builder {
    let config = config::current().conversations;
    let table = db::table(config.conversations_table);
    match config.connection {
        Some(connection) => table.connection(connection),
        None => table,
    }
}

fn messages() -> db::Builder {
    let config = config::current().conversations;
    let table = db::table(config.messages_table);
    match config.connection {
        Some(connection) => table.connection(connection),
        None => table,
    }
}

fn keys(participant: Option<&Participant>) -> (Option<String>, Option<i64>) {
    match participant {
        Some(participant) => (Some(participant.kind.clone()), participant.id.parse::<i64>().ok()),
        None => (None, None),
    }
}

/// `latestConversationId()`.
async fn db_latest_conversation_id(participant: &Participant, agent: &str) -> laravel::Result<Option<String>> {
    let (kind, id) = keys(Some(participant));
    messages()
        .filter(col("participant_type").eq(kind))
        .filter(col("participant_id").eq(id))
        .filter(col("agent").eq(agent.to_owned()))
        .order_by(col("id").desc())
        .value("conversation_id")
        .await
}

/// `storeConversation()`.
async fn db_store_conversation(
    participant: Option<&Participant>,
    title: &str,
    id: Option<String>,
) -> laravel::Result<String> {
    let id = id.unwrap_or_else(|| laravel::str::uuid7().to_string());
    let (kind, key) = keys(participant);
    let now = laravel::now().timestamp();
    conversations()
        .insert(
            Values::new()
                .set("id", id.clone())
                .set("participant_type", kind)
                .set("participant_id", key)
                .set("title", title.to_owned())
                .set("created_at", now)
                .set("updated_at", now),
        )
        .await?;
    Ok(id)
}

async fn touch(conversation_id: &str) -> laravel::Result<()> {
    conversations()
        .filter(col("id").eq(conversation_id.to_owned()))
        .update(Values::new().set("updated_at", laravel::now().timestamp()))
        .await?;
    Ok(())
}

/// A version 7 UUID for a stored message that's larger than every one this process made before.
///
/// The store orders a conversation's messages by ID, as PHP's does, and PHP's `Str::uuid7()` keeps
/// increasing within a millisecond. A prompt and a quick reply are often saved in the same
/// millisecond, so an ID that isn't larger than the last one takes the last one's millisecond and
/// adds one to its random bits.
fn message_id() -> String {
    // The 74 random bits sit below the version (bits 76..80) and around the variant (bits 62..64)...
    const RAND_B: u128 = (1 << 62) - 1;
    const RAND_A: u128 = 0xfff << 64;

    static LAST: Mutex<u128> = Mutex::new(0);

    let fresh = laravel::str::uuid7().as_u128();
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let next = if fresh > *last {
        fresh
    } else if *last & RAND_B != RAND_B {
        *last + 1
    } else if *last & RAND_A != RAND_A {
        (*last & !RAND_B) + (1 << 64)
    } else {
        // Every random bit is set: the next millisecond, with the random bits cleared.
        (((*last >> 80) + 1) << 80) | (fresh & !(RAND_A | RAND_B) & ((1 << 80) - 1))
    };
    *last = next;

    laravel::str::Uuid::from_u128(next).to_string()
}

fn message_row(id: &str, conversation_id: &str, participant: Option<&Participant>, agent: &str, role: &str) -> Values {
    let (kind, key) = keys(participant);
    let now = laravel::now().timestamp();
    Values::new()
        .set("id", id.to_owned())
        .set("conversation_id", conversation_id.to_owned())
        .set("participant_type", kind)
        .set("participant_id", key)
        .set("agent", agent.to_owned())
        .set("role", role.to_owned())
        .set("created_at", now)
        .set("updated_at", now)
}

/// `storeUserMessage()`.
async fn db_store_user_message(
    conversation_id: &str,
    participant: Option<&Participant>,
    agent: &str,
    content: &str,
    attachments: &[crate::files::File],
) -> laravel::Result<String> {
    let id = message_id();
    let attachments = Value::Array(attachments.iter().map(crate::files::File::to_array).collect()).to_string();
    messages()
        .insert(
            message_row(&id, conversation_id, participant, agent, "user")
                .set("content", content.to_owned())
                .set("attachments", attachments)
                .set("steps", "[]".to_owned())
                .set("usage", "[]".to_owned())
                .set("meta", "[]".to_owned())
                .set("status", "completed".to_owned()),
        )
        .await?;
    touch(conversation_id).await?;
    Ok(id)
}

/// `statusFor()`.
fn status_for(error: Option<&str>, pending: &[crate::approvals::PendingApproval]) -> &'static str {
    if error.is_some() {
        "failed"
    } else if !pending.is_empty() {
        "paused"
    } else {
        "completed"
    }
}

/// `toolCallsFor()`: each call with its result and, for a call waiting for approval, its
/// reason, without the reasoning keys.
fn tool_calls_for(
    calls: &[ToolCall],
    results: &[ToolResult],
    pending: &[crate::approvals::PendingApproval],
) -> Vec<Value> {
    calls
        .iter()
        .map(|call| {
            let mut stored = Map::new();
            stored.insert("id".into(), json!(call.id));
            stored.insert("name".into(), json!(call.name));
            stored.insert("arguments".into(), Value::Object(call.arguments.clone()));
            stored.insert("result_id".into(), json!(call.result_id));
            if let Some(signature) = &call.thought_signature {
                stored.insert("thought_signature".into(), json!(signature));
            }
            if let Some(approval) = pending.iter().find(|approval| approval.id == call.id) {
                stored.insert("approval_reason".into(), json!(approval.reason));
            }
            if let Some(result) = results.iter().find(|result| result.id == call.id) {
                stored.insert("result".into(), result.result.clone());
                stored.insert("denied".into(), json!(result.denied));
                stored.insert("failed".into(), json!(result.failed));
            }
            Value::Object(stored)
        })
        .collect()
}

/// `contentFor()`: the text of the steps, a step after tool calls starting a new paragraph.
fn content_for(steps: &[Value]) -> String {
    let mut chunks: Vec<String> = vec![String::new()];
    let mut previous_had_calls = false;
    for step in steps {
        if previous_had_calls {
            chunks.push(String::new());
        }
        chunks
            .last_mut()
            .expect("a chunk")
            .push_str(step["content"].as_str().unwrap_or_default());
        previous_had_calls = step["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty());
    }
    chunks
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `storeAssistantMessage()`.
#[allow(clippy::too_many_arguments)]
async fn db_store_assistant_message(
    conversation_id: &str,
    participant: Option<&Participant>,
    agent: &str,
    text: &str,
    steps: &[Step],
    usage: &TextUsage,
    meta: &Meta,
    structured: bool,
    error: Option<&str>,
    pending: &[crate::approvals::PendingApproval],
) -> laravel::Result<String> {
    let id = message_id();
    let stored_steps: Vec<Value> = if steps.is_empty() {
        vec![
            json!({ "content": text, "tool_calls": [], "reasoning": "", "replay_blocks": [], "provider_tool_calls": [] }),
        ]
    } else {
        steps
            .iter()
            .map(|step| {
                json!({
                    "content": step.text,
                    "tool_calls": tool_calls_for(&step.tool_calls, &step.tool_results, pending),
                    "reasoning": step.reasoning,
                    "replay_blocks": [],
                    "provider_tool_calls": [],
                })
            })
            .collect()
    };
    let content = if structured {
        text.to_owned()
    } else {
        content_for(&stored_steps)
    };
    let mut meta = serde_json::to_value(meta).unwrap_or_else(|_| json!({}));
    if let Some(error) = error {
        meta["error"] = json!(error);
    }
    let status = status_for(error, pending);
    messages()
        .insert(
            message_row(&id, conversation_id, participant, agent, "assistant")
                .set("content", content)
                .set("attachments", "[]".to_owned())
                .set("steps", Value::Array(stored_steps).to_string())
                .set("usage", serde_json::to_string(usage).unwrap_or_else(|_| "[]".into()))
                .set("meta", meta.to_string())
                .set("status", status.to_owned()),
        )
        .await?;
    touch(conversation_id).await?;
    Ok(id)
}

/// `getLatestConversationMessages()`: the newest `limit` messages, oldest first, with each
/// assistant turn as its steps' messages and tool results.
async fn db_latest_messages(conversation_id: &str, limit: usize) -> laravel::Result<Vec<Message>> {
    let rows: Vec<(String, String, String, String, String, String)> = messages()
        .filter(col("conversation_id").eq(conversation_id.to_owned()))
        .order_by(col("id").desc())
        .limit(limit as u64)
        .select([
            col("role"),
            col("content"),
            col("steps"),
            col("meta"),
            col("status"),
            col("attachments"),
        ])
        .get()
        .await?;
    let mut result = Vec::new();
    for (role, content, steps, meta, status, attachments) in rows.into_iter().rev() {
        if role == "user" {
            // `rehydrateAttachments()`.
            let attachments: Vec<crate::files::File> = serde_json::from_str::<Value>(&attachments)
                .ok()
                .and_then(|attachments| attachments.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(crate::files::File::from_array)
                .collect();
            result.push(Message::user_with(content, attachments));
            continue;
        }
        let provider = serde_json::from_str::<Value>(&meta)
            .ok()
            .and_then(|meta| meta["provider"].as_str().map(str::to_owned));
        let failed = status == "failed";
        let steps: Vec<Value> = serde_json::from_str::<Value>(&steps)
            .ok()
            .and_then(|steps| steps.as_array().cloned())
            .unwrap_or_default();
        for step in steps {
            let content = step["content"].as_str().unwrap_or_default().to_owned();
            let all_calls = step["tool_calls"].as_array().cloned().unwrap_or_default();
            let paused = status == "paused";
            let replayed: Vec<&Value> = all_calls
                .iter()
                .filter(|call| {
                    failed || call.get("result").is_some() || (paused && call.get("approval_reason").is_some())
                })
                .collect();
            let tool_calls: Vec<ToolCall> = replayed
                .iter()
                .map(|call| {
                    let mut tool_call = ToolCall::new(
                        call["id"].as_str().unwrap_or_default(),
                        call["name"].as_str().unwrap_or_default(),
                        call["arguments"].as_object().cloned().unwrap_or_default(),
                    );
                    tool_call.result_id = call["result_id"].as_str().map(str::to_owned);
                    tool_call.thought_signature = call["thought_signature"].as_str().map(str::to_owned);
                    tool_call
                })
                .collect();
            let tool_results: Vec<ToolResult> = replayed
                .iter()
                .filter(|call| failed || call.get("result").is_some())
                .map(|call| ToolResult {
                    id: call["id"].as_str().unwrap_or_default().to_owned(),
                    name: call["name"].as_str().unwrap_or_default().to_owned(),
                    arguments: call["arguments"].as_object().cloned().unwrap_or_default(),
                    result: call.get("result").cloned().unwrap_or_else(|| {
                        json!("This tool call was interrupted before a result was recorded, so it may or may not have run.")
                    }),
                    result_id: call["result_id"].as_str().map(str::to_owned),
                    denied: call["denied"].as_bool().unwrap_or(false),
                    failed: call["failed"].as_bool().unwrap_or(false),
                })
                .collect();
            if !(content.is_empty() && tool_calls.is_empty()) {
                result.push(Message::Assistant {
                    content,
                    tool_calls,
                    replay_blocks: Vec::new(),
                    replay_blocks_provider: provider.clone(),
                });
            }
            if !tool_results.is_empty() {
                result.push(Message::ToolResult { tool_results });
            }
        }
    }
    Ok(result)
}

/// What `RememberConversation` needs from an agent before the prompt runs.
#[derive(Clone)]
pub(crate) struct Turn {
    pub(crate) pending_id: Option<String>,
    pub(crate) participant: Option<Participant>,
    pub(crate) remembers: bool,
    pub(crate) attachments: Vec<crate::files::File>,
}

/// The turn to record afterwards: `RememberConversation::handle()`'s pending conversation ID.
pub(crate) fn turn_for(state: Option<&ConversationState>) -> Option<Turn> {
    let state = state?;
    let current = state.current();
    let participant = state.participant();
    Some(Turn {
        attachments: Vec::new(),
        remembers: participant.is_some() || current.is_some(),
        pending_id: current.is_none().then(|| laravel::str::uuid7().to_string()),
        participant,
    })
}

/// The stored history a remembering agent prompts with: its `messages()`.
pub(crate) async fn history(state: Option<&ConversationState>, max_messages: usize) -> laravel::Result<Vec<Message>> {
    match state.and_then(ConversationState::current) {
        Some(id) => store().await.latest_conversation_messages(&id, max_messages).await,
        None => Ok(Vec::new()),
    }
}

/// Starts remembering: the stored history to prompt with, and the turn to record afterwards.
pub(crate) async fn begin(
    state: Option<&ConversationState>,
    max_messages: usize,
) -> laravel::Result<(Vec<Message>, Option<Turn>)> {
    let turn = turn_for(state);
    let history = history(state, max_messages).await?;
    Ok((history, turn))
}

/// `generateTitle()`: a title from the title agent, or the prompt cut to a length.
async fn generate_title(prompt: &str, provider: &str, faked: bool) -> String {
    let limit = |text: &str, length: usize| -> String {
        if text.chars().count() <= length {
            return text.to_owned();
        }
        let cut: String = text.chars().take(length).collect();
        let cut = match cut.rfind(char::is_whitespace) {
            Some(space) if space > 0 => cut[..space].to_owned(),
            _ => cut,
        };
        format!("{}...", cut.trim_end())
    };
    if !config::current().conversations.generate_title {
        return limit(prompt, 50);
    }
    let excerpt = limit(prompt, 500);
    // A faked conversation must not reach a real provider for its title.
    if faked && !crate::testing::is_faked::<ConversationTitleAgent>() {
        let words: Vec<&str> = excerpt.split_whitespace().collect();
        let mut fake = format!(
            "Fake response for prompt: {}",
            words.iter().take(10).copied().collect::<Vec<_>>().join(" ")
        );
        if words.len() > 10 {
            fake.push_str("...");
        }
        return if fake.chars().count() > 100 {
            format!("{}...", fake.chars().take(100).collect::<String>())
        } else {
            fake
        };
    }
    match ConversationTitleAgent.prompt(excerpt).provider(provider).await {
        Ok(response) => {
            let title = response.text;
            if title.chars().count() > 100 {
                format!("{}...", title.chars().take(100).collect::<String>())
            } else {
                title
            }
        }
        Err(_) => limit(prompt, 100),
    }
}

/// Records the turn: the conversation when it's new, the user's message and the answer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn remember(
    state: &ConversationState,
    turn: &Turn,
    agent: &str,
    provider: &str,
    prompt: &str,
    response: &crate::responses::AgentResponse,
    error: Option<&str>,
    faked: bool,
) -> laravel::Result<Option<String>> {
    remember_parts(
        state,
        turn,
        agent,
        provider,
        prompt,
        &response.text,
        &response.steps,
        &response.usage,
        &response.meta,
        response.structured.is_some(),
        error,
        faked,
        &response.pending_approvals,
    )
    .await
}

/// Records a turn from its parts.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn remember_parts(
    state: &ConversationState,
    turn: &Turn,
    agent: &str,
    provider: &str,
    prompt: &str,
    text: &str,
    steps: &[Step],
    usage: &TextUsage,
    meta: &Meta,
    structured: bool,
    error: Option<&str>,
    faked: bool,
    pending: &[crate::approvals::PendingApproval],
) -> laravel::Result<Option<String>> {
    if !(turn.remembers || !pending.is_empty()) {
        return Ok(None);
    }
    let participant = turn.participant.as_ref();
    let store = store().await;
    if turn.pending_id.is_some() || state.current().is_none() {
        let title = generate_title(prompt, provider, faked).await;
        let id = store
            .store_conversation(participant, &title, turn.pending_id.clone())
            .await?;
        state.set_id(id);
    }
    let conversation_id = state.current().expect("a conversation");
    store
        .store_user_message(&conversation_id, participant, agent, prompt, &turn.attachments)
        .await?;
    let answer = StoredAnswer {
        agent,
        text,
        steps,
        usage,
        meta,
        structured,
        pending,
        resuming: false,
    };
    store
        .store_assistant_message(&conversation_id, participant, answer, error)
        .await?;
    Ok(Some(conversation_id))
}

/// Records a resumed turn: `storeApprovalResults()`, then `storeAssistantMessage()`, which
/// continues the paused row.
pub(crate) async fn remember_resumed(
    state: &ConversationState,
    approval_results: &[ToolResult],
    response: &crate::responses::AgentResponse,
    error: Option<&str>,
) -> laravel::Result<Option<String>> {
    let Some(conversation_id) = state.current() else {
        return Ok(None);
    };
    let store = store().await;
    store.store_approval_results(&conversation_id, approval_results).await?;
    let participant = state.participant();
    let answer = StoredAnswer {
        agent: "",
        text: &response.text,
        steps: &response.steps,
        usage: &response.usage,
        meta: &response.meta,
        structured: response.structured.is_some(),
        pending: &response.pending_approvals,
        resuming: true,
    };
    store
        .store_assistant_message(&conversation_id, participant.as_ref(), answer, error)
        .await?;
    Ok(Some(conversation_id))
}

/// The paused assistant row of a conversation: `pausedRowFor()`.
async fn paused_row(conversation_id: &str) -> laravel::Result<Option<(String, String, String, String)>> {
    messages()
        .filter(col("conversation_id").eq(conversation_id.to_owned()))
        .filter(col("role").eq("assistant"))
        .filter(col("status").eq("paused"))
        .order_by(col("id").desc())
        .select([col("id"), col("content"), col("steps"), col("usage")])
        .first()
        .await
}

fn decoded_steps(steps: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(steps)
        .ok()
        .and_then(|steps| steps.as_array().cloned())
        .unwrap_or_default()
}

/// `storeApprovalResults()`: the decided calls of the paused row get their results.
async fn db_store_approval_results(conversation_id: &str, approval_results: &[ToolResult]) -> laravel::Result<()> {
    let Some((row_id, _, old_steps, _)) = paused_row(conversation_id).await? else {
        return Ok(());
    };
    let mut steps = decoded_steps(&old_steps);
    for step in &mut steps {
        if let Some(calls) = step["tool_calls"].as_array_mut() {
            for call in calls {
                if let Some(result) = approval_results.iter().find(|result| call["id"] == json!(result.id)) {
                    call["arguments"] = Value::Object(result.arguments.clone());
                    call["result"] = result.result.clone();
                    call["denied"] = json!(result.denied);
                    call["failed"] = json!(result.failed);
                }
            }
        }
    }
    messages()
        .filter(col("id").eq(row_id))
        .update(
            Values::new()
                .set("steps", Value::Array(steps).to_string())
                .set("updated_at", laravel::now().timestamp()),
        )
        .await?;
    Ok(())
}

/// `resumePausedRow()`: the new steps are appended to the paused row, and its usage, content
/// and status updated.
async fn db_resume_paused_row(
    conversation_id: &str,
    paused: (String, String, String, String),
    answer: &StoredAnswer<'_>,
    error: Option<&str>,
) -> laravel::Result<String> {
    let (row_id, old_content, old_steps, old_usage) = paused;
    let mut steps = decoded_steps(&old_steps);
    for step in answer.steps {
        steps.push(json!({
            "content": step.text,
            "tool_calls": tool_calls_for(&step.tool_calls, &step.tool_results, answer.pending),
            "reasoning": step.reasoning,
            "replay_blocks": [],
            "provider_tool_calls": [],
        }));
    }
    let mut content = content_for(&steps);
    if content.trim().is_empty() {
        content = old_content;
    }
    let previous: TextUsage = serde_json::from_str(&old_usage).unwrap_or_default();
    let mut meta = serde_json::to_value(answer.meta).unwrap_or_else(|_| json!({}));
    if let Some(error) = error {
        meta["error"] = json!(error);
    }
    messages()
        .filter(col("id").eq(row_id.clone()))
        .update(
            Values::new()
                .set("content", content)
                .set("steps", Value::Array(steps).to_string())
                .set(
                    "usage",
                    serde_json::to_string(&previous.add(answer.usage)).unwrap_or_default(),
                )
                .set("meta", meta.to_string())
                .set("status", status_for(error, answer.pending).to_owned())
                .set("updated_at", laravel::now().timestamp()),
        )
        .await?;
    touch(conversation_id).await?;
    Ok(row_id)
}

// ---------------------------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------------------------

/// A stored message's status: `MessageStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageStatus {
    /// `completed`.
    Completed,
    /// `failed`.
    Failed,
    /// `paused`, waiting for tool approvals.
    Paused,
}

impl MessageStatus {
    /// The status's value.
    #[must_use]
    pub const fn value(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Paused => "paused",
        }
    }

    /// `MessageStatus::from()`, completed for an unknown value.
    #[must_use]
    pub fn from_value(value: &str) -> Self {
        match value {
            "failed" => Self::Failed,
            "paused" => Self::Paused,
            _ => Self::Completed,
        }
    }
}

/// A message as stored: `Laravel\Ai\Storage\StoredMessage`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    /// The ID.
    pub id: String,
    /// `user` or `assistant`.
    pub role: String,
    /// The text.
    pub content: String,
    /// When it was stored, as the database gives it.
    pub created_at: Option<String>,
    /// The usage.
    pub usage: Value,
    /// The meta.
    pub meta: Value,
    /// The steps.
    pub steps: Vec<Value>,
    /// The status.
    pub status: MessageStatus,
    /// The attachments.
    pub attachments: Vec<Value>,
}

impl StoredMessage {
    fn decoded(json: &str) -> Value {
        serde_json::from_str::<Value>(json)
            .ok()
            .filter(|value| value.is_object() || value.is_array())
            .unwrap_or_else(|| json!([]))
    }

    fn list(json: &str) -> Vec<Value> {
        match Self::decoded(json) {
            Value::Array(items) => items,
            Value::Object(items) => items.into_iter().map(|(_, item)| item).collect(),
            _ => Vec::new(),
        }
    }

    /// The message as JSON: `toArray()`.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "role": self.role,
            "content": self.content,
            "created_at": self.created_at,
            "usage": self.usage,
            "meta": self.meta,
            "steps": self.steps,
            "status": self.status.value(),
            "attachments": self.attachments,
        })
    }
}

/// The answer of a turn, to store: `AgentPrompt` and `AgentResponse` as
/// `storeAssistantMessage()` reads them.
#[derive(Debug, Clone, Copy)]
pub struct StoredAnswer<'a> {
    /// The agent's type name.
    pub agent: &'a str,
    /// The text.
    pub text: &'a str,
    /// The steps.
    pub steps: &'a [Step],
    /// The usage.
    pub usage: &'a TextUsage,
    /// The meta.
    pub meta: &'a Meta,
    /// Whether the answer is structured output.
    pub structured: bool,
    /// The calls waiting for approval.
    pub pending: &'a [crate::approvals::PendingApproval],
    /// Whether it continues a run paused for approvals: `$prompt->hasApprovalDecisions()`.
    pub resuming: bool,
}

/// Where conversations are kept: `Laravel\Ai\Contracts\ConversationStore`, with the optional
/// `PaginatesConversations` and `VerifiesConversationOwnership` methods. Register your own with
/// [`ConversationStoreBinding`].
pub trait ConversationStore: Send + Sync + 'static {
    /// The participant's latest conversation with the agent: `latestConversationId()`.
    fn latest_conversation_id<'a>(
        &'a self,
        participant: &'a Participant,
        agent: &'a str,
    ) -> BoxFuture<'a, laravel::Result<Option<String>>>;

    /// Stores a new conversation and returns its ID: `storeConversation()`.
    fn store_conversation<'a>(
        &'a self,
        participant: Option<&'a Participant>,
        title: &'a str,
        id: Option<String>,
    ) -> BoxFuture<'a, laravel::Result<String>>;

    /// Stores the user's message and returns its ID: `storeUserMessage()`.
    fn store_user_message<'a>(
        &'a self,
        conversation_id: &'a str,
        participant: Option<&'a Participant>,
        agent: &'a str,
        content: &'a str,
        attachments: &'a [crate::files::File],
    ) -> BoxFuture<'a, laravel::Result<String>>;

    /// Stores the agent's answer, or continues the paused row a resumed run answers:
    /// `storeAssistantMessage()`.
    fn store_assistant_message<'a>(
        &'a self,
        conversation_id: &'a str,
        participant: Option<&'a Participant>,
        answer: StoredAnswer<'a>,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, laravel::Result<Option<String>>>;

    /// The newest messages, oldest first: `getLatestConversationMessages()`.
    fn latest_conversation_messages<'a>(
        &'a self,
        conversation_id: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, laravel::Result<Vec<Message>>>;

    /// Records the results of the approved, edited and rejected calls: `storeApprovalResults()`.
    fn store_approval_results<'a>(
        &'a self,
        conversation_id: &'a str,
        results: &'a [ToolResult],
    ) -> BoxFuture<'a, laravel::Result<()>>;

    /// Whether the conversation belongs to the participant, or `None` for a store that can't
    /// tell: `VerifiesConversationOwnership::conversationBelongsTo()`.
    fn conversation_belongs_to<'a>(
        &'a self,
        conversation_id: &'a str,
        participant: Option<&'a Participant>,
    ) -> BoxFuture<'a, laravel::Result<Option<bool>>> {
        let _ = (conversation_id, participant);
        Box::pin(async { Ok(None) })
    }

    /// A page of the conversation's messages, newest first, or `None` for a store that doesn't
    /// paginate: `PaginatesConversations::paginateConversationMessages()`.
    fn paginate_conversation_messages<'a>(
        &'a self,
        conversation_id: &'a str,
        per_page: u64,
        cursor_name: &'a str,
        cursor: Option<String>,
    ) -> BoxFuture<'a, laravel::Result<Option<laravel::pagination::CursorPaginator<StoredMessage>>>> {
        let _ = (conversation_id, per_page, cursor_name, cursor);
        Box::pin(async { Ok(None) })
    }
}

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The conversations in the `agent_conversations` and `agent_conversation_messages` tables:
/// `DatabaseConversationStore`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DatabaseConversationStore;

impl ConversationStore for DatabaseConversationStore {
    fn latest_conversation_id<'a>(
        &'a self,
        participant: &'a Participant,
        agent: &'a str,
    ) -> BoxFuture<'a, laravel::Result<Option<String>>> {
        Box::pin(db_latest_conversation_id(participant, agent))
    }

    fn store_conversation<'a>(
        &'a self,
        participant: Option<&'a Participant>,
        title: &'a str,
        id: Option<String>,
    ) -> BoxFuture<'a, laravel::Result<String>> {
        Box::pin(db_store_conversation(participant, title, id))
    }

    fn store_user_message<'a>(
        &'a self,
        conversation_id: &'a str,
        participant: Option<&'a Participant>,
        agent: &'a str,
        content: &'a str,
        attachments: &'a [crate::files::File],
    ) -> BoxFuture<'a, laravel::Result<String>> {
        Box::pin(db_store_user_message(
            conversation_id,
            participant,
            agent,
            content,
            attachments,
        ))
    }

    fn store_assistant_message<'a>(
        &'a self,
        conversation_id: &'a str,
        participant: Option<&'a Participant>,
        answer: StoredAnswer<'a>,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, laravel::Result<Option<String>>> {
        Box::pin(async move {
            if answer.resuming
                && let Some(paused) = paused_row(conversation_id).await?
            {
                return db_resume_paused_row(conversation_id, paused, &answer, error)
                    .await
                    .map(Some);
            }
            db_store_assistant_message(
                conversation_id,
                participant,
                answer.agent,
                answer.text,
                answer.steps,
                answer.usage,
                answer.meta,
                answer.structured,
                error,
                answer.pending,
            )
            .await
            .map(Some)
        })
    }

    fn latest_conversation_messages<'a>(
        &'a self,
        conversation_id: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, laravel::Result<Vec<Message>>> {
        Box::pin(db_latest_messages(conversation_id, limit))
    }

    fn store_approval_results<'a>(
        &'a self,
        conversation_id: &'a str,
        results: &'a [ToolResult],
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(db_store_approval_results(conversation_id, results))
    }

    fn conversation_belongs_to<'a>(
        &'a self,
        conversation_id: &'a str,
        participant: Option<&'a Participant>,
    ) -> BoxFuture<'a, laravel::Result<Option<bool>>> {
        Box::pin(async move {
            let Some(participant) = participant else {
                return Ok(Some(false));
            };
            let (kind, key) = keys(Some(participant));
            let Some(key) = key else {
                return Ok(Some(false));
            };
            let found: Option<String> = conversations()
                .filter(col("id").eq(conversation_id.to_owned()))
                .filter(col("participant_type").eq(kind))
                .filter(col("participant_id").eq(key))
                .value("id")
                .await?;
            Ok(Some(found.is_some()))
        })
    }

    fn paginate_conversation_messages<'a>(
        &'a self,
        conversation_id: &'a str,
        per_page: u64,
        cursor_name: &'a str,
        cursor: Option<String>,
    ) -> BoxFuture<'a, laravel::Result<Option<laravel::pagination::CursorPaginator<StoredMessage>>>> {
        Box::pin(async move {
            type Row = (
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            );
            let mut page = messages()
                .filter(col("conversation_id").eq(conversation_id.to_owned()))
                .order_by(col("id").desc())
                .select([
                    col("id"),
                    col("role"),
                    col("content"),
                    col("created_at"),
                    col("usage"),
                    col("meta"),
                    col("steps"),
                    col("status"),
                    col("attachments"),
                ])
                .cursor_paginate::<Row>(per_page)
                .cursor_name(cursor_name);
            if let Some(cursor) = cursor {
                page = page.cursor(cursor);
            }
            let page = page.await?;
            Ok(Some(page.map(
                |(id, role, content, created_at, usage, meta, steps, status, attachments)| StoredMessage {
                    id,
                    role,
                    content: content.unwrap_or_default(),
                    created_at: created_at.filter(|value| !value.is_empty()),
                    usage: StoredMessage::decoded(usage.as_deref().unwrap_or_default()),
                    meta: StoredMessage::decoded(meta.as_deref().unwrap_or_default()),
                    steps: StoredMessage::list(steps.as_deref().unwrap_or_default()),
                    status: MessageStatus::from_value(status.as_deref().unwrap_or_default()),
                    attachments: StoredMessage::list(attachments.as_deref().unwrap_or_default()),
                },
            )))
        })
    }
}

/// Your own [`ConversationStore`], registered in the container instead of
/// [`DatabaseConversationStore`]: `$app->bind(ConversationStore::class, ...)`.
///
/// ```ignore
/// fn register(&self, app: &mut laravel::container::Registrar) {
///     app.instance(ConversationStoreBinding::new(RedisConversationStore::default()));
/// }
/// ```
#[derive(Clone)]
pub struct ConversationStoreBinding(std::sync::Arc<dyn ConversationStore>);

impl ConversationStoreBinding {
    /// Binds `store`.
    pub fn new(store: impl ConversationStore) -> Self {
        Self(std::sync::Arc::new(store))
    }
}

/// The application's conversation store: `resolve(ConversationStore::class)`.
pub async fn store() -> std::sync::Arc<dyn ConversationStore> {
    match laravel::container::resolve::<ConversationStoreBinding>().await {
        Ok(binding) => std::sync::Arc::clone(&binding.0),
        Err(_) => std::sync::Arc::new(DatabaseConversationStore),
    }
}

/// `ConversationTitleAgent`.
pub struct ConversationTitleAgent;

impl Agent for ConversationTitleAgent {
    fn instructions(&self) -> String {
        "Generate a concise 3-5 word title for a conversation that starts with the following message. Use the same language as the message. Respond with only the title, no quotes or punctuation.".into()
    }
}

#[cfg(test)]
mod tests {
    use super::message_id;

    #[test]
    fn message_ids_keep_increasing_within_a_millisecond() {
        let ids: Vec<String> = (0..10_000).map(|_| message_id()).collect();

        assert!(ids.windows(2).all(|pair| pair[1] > pair[0]));
        assert!(ids.iter().all(|id| id.as_bytes()[14] == b'7'));
        assert!(
            ids.iter()
                .all(|id| matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'))
        );
    }
}
