//! Conversation memory: `RemembersConversations` over the conversation tables.

use futures_util::StreamExt;
use laravel::db::{self, col};
use laravel::http::client;
use laravel::model::{create, model};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_ai::conversations::ConversationTitleAgent;
use laravel_ai::{Agent, AiServiceProvider, ConversationState, RemembersConversations};
use serde_json::json;

laravel::db::migrations!(fn migrations = "tests/database/migrations");

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("DATABASE_URL", "sqlite::memory:"), ("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .with_migrations(migrations())
        .refresh_database()
        .create()
}

#[derive(Default)]
struct SalesCoach {
    conversation: ConversationState,
}

impl Agent for SalesCoach {
    fn instructions(&self) -> String {
        "You are a sales coach.".into()
    }

    fn conversation(&self) -> Option<&ConversationState> {
        Some(&self.conversation)
    }
}

fn openai_text(text: &str) -> serde_json::Value {
    json!({
        "model": "gpt-6.2-sol",
        "status": "completed",
        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
        "usage": { "input_tokens": 10, "output_tokens": 5 },
    })
}

async fn user() -> laravel::Result<User> {
    create!(User { name: "Taylor" }).await
}

#[laravel::test(app = create)]
async fn conversations_are_stored_and_continued(_app: Application) -> laravel::Result<()> {
    let _titles = ConversationTitleAgent::fake(["Closing deals"]);
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_text("Ask for the sale."))
            .push(openai_text("Follow up tomorrow.")),
    );
    let user = user().await?;

    let first = SalesCoach::default().for_user(&user).prompt("How do I close?").await?;
    let conversation_id = first.conversation_id.clone().expect("a conversation");

    let title: Option<String> = db::table("agent_conversations")
        .filter(col("id").eq(conversation_id.clone()))
        .value("title")
        .await?;
    assert_eq!(title.as_deref(), Some("Closing deals"));
    let rows: Vec<(String, String, String)> = db::table("agent_conversation_messages")
        .select([col("role"), col("content"), col("status")])
        .order_by(col("id"))
        .get()
        .await?;
    assert_eq!(
        rows,
        [
            ("user".to_owned(), "How do I close?".to_owned(), "completed".to_owned()),
            (
                "assistant".to_owned(),
                "Ask for the sale.".to_owned(),
                "completed".to_owned()
            ),
        ]
    );

    let second = SalesCoach::default()
        .continue_conversation(&conversation_id, &user)
        .prompt("And then?")
        .await?;
    assert_eq!(second.conversation_id.as_deref(), Some(conversation_id.as_str()));
    // The stored turn is replayed before the new prompt.
    http.assert_sent(|request| {
        let input = &request.data()["input"];
        input[1]["content"][0]["text"] == "How do I close?"
            && input[2]["content"][0]["text"] == "Ask for the sale."
            && input[3]["content"][0]["text"] == "And then?"
    });
    let count: i64 = db::table("agent_conversation_messages").count().await? as i64;
    assert_eq!(count, 4);

    let last = SalesCoach::default().continue_last_conversation(&user).await?;
    assert_eq!(last.current_conversation().as_deref(), Some(conversation_id.as_str()));
    Ok(())
}

#[laravel::test(app = create)]
async fn agents_without_a_participant_or_conversation_store_nothing(_app: Application) -> laravel::Result<()> {
    let _fake = SalesCoach::fake(["Hi"]);
    let response = SalesCoach::default().prompt("Hello").await?;
    assert_eq!(response.conversation_id, None);
    assert_eq!(db::table("agent_conversations").count().await?, 0);
    Ok(())
}

#[laravel::test(app = create)]
async fn faked_agents_remember_with_a_faked_title(_app: Application) -> laravel::Result<()> {
    let _fake = SalesCoach::fake(["Hi there"]);
    let user = user().await?;
    let response = SalesCoach::default().for_user(&user).prompt("Hello coach").await?;
    let title: Option<String> = db::table("agent_conversations")
        .filter(col("id").eq(response.conversation_id.expect("a conversation")))
        .value("title")
        .await?;
    assert_eq!(title.as_deref(), Some("Fake response for prompt: Hello coach"));
    Ok(())
}

#[laravel::test(app = create)]
async fn streamed_answers_are_remembered(_app: Application) -> laravel::Result<()> {
    let _fake = SalesCoach::fake(["Streamed answer"]);
    let user = user().await?;
    let mut stream = SalesCoach::default().for_user(&user).stream("Hello")?;
    let conversation_id = stream
        .conversation_id()
        .map(str::to_owned)
        .expect("the pending conversation");
    while let Some(event) = stream.next().await {
        event?;
    }
    let content: Option<String> = db::table("agent_conversation_messages")
        .filter(col("conversation_id").eq(conversation_id))
        .filter(col("role").eq("assistant"))
        .value("content")
        .await?;
    assert_eq!(content.as_deref(), Some("Streamed answer"));
    Ok(())
}

#[laravel::test(app = create)]
async fn the_store_paginates_and_verifies_ownership(_app: Application) -> laravel::Result<()> {
    let _titles = ConversationTitleAgent::fake(["Paged"]);
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence().push(openai_text("One.")).push(openai_text("Two.")),
    );
    let user = user().await?;
    let first = SalesCoach::default().for_user(&user).prompt("First?").await?;
    let conversation_id = first.conversation_id.clone().unwrap();
    SalesCoach::default()
        .continue_conversation(&conversation_id, &user)
        .prompt("Second?")
        .await?;

    let store = laravel_ai::conversations::store().await;
    let page = store
        .paginate_conversation_messages(&conversation_id, 3, "cursor", None)
        .await?
        .expect("the database store paginates");
    let roles: Vec<&str> = page.items().iter().map(|message| message.role.as_str()).collect();
    let owner = laravel_ai::conversations::Participant::model(&user);
    let stranger = laravel_ai::conversations::Participant::new(owner.kind.clone(), 999);

    assert_eq!(roles, ["assistant", "user", "assistant"]);
    assert_eq!(page.items()[0].content, "Two.");
    assert_eq!(
        page.items()[0].status,
        laravel_ai::conversations::MessageStatus::Completed
    );
    assert!(page.has_more_pages());
    assert_eq!(
        store.conversation_belongs_to(&conversation_id, Some(&owner)).await?,
        Some(true)
    );
    assert_eq!(
        store.conversation_belongs_to(&conversation_id, Some(&stranger)).await?,
        Some(false)
    );
    assert_eq!(
        store.conversation_belongs_to(&conversation_id, None).await?,
        Some(false)
    );
    Ok(())
}

mod custom_store {
    use std::sync::{Arc, Mutex};

    use laravel::testing::prelude::*;
    use laravel_ai::conversations::{ConversationStore, ConversationStoreBinding, Participant, StoredAnswer};
    use laravel_ai::messages::Message;
    use laravel_ai::{Agent, AiServiceProvider, ConversationState, RemembersConversations};

    type Future<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = laravel::Result<T>> + Send + 'a>>;

    /// Keeps the messages in memory.
    #[derive(Clone, Default)]
    struct MemoryStore(Arc<Mutex<Vec<(String, String)>>>);

    impl ConversationStore for MemoryStore {
        fn latest_conversation_id<'a>(
            &'a self,
            _participant: &'a Participant,
            _agent: &'a str,
        ) -> Future<'a, Option<String>> {
            Box::pin(async { Ok(Some("memory".into())) })
        }

        fn store_conversation<'a>(
            &'a self,
            _participant: Option<&'a Participant>,
            _title: &'a str,
            _id: Option<String>,
        ) -> Future<'a, String> {
            Box::pin(async { Ok("memory".into()) })
        }

        fn store_user_message<'a>(
            &'a self,
            _conversation_id: &'a str,
            _participant: Option<&'a Participant>,
            _agent: &'a str,
            content: &'a str,
            _attachments: &'a [laravel_ai::files::File],
        ) -> Future<'a, String> {
            self.0.lock().unwrap().push(("user".into(), content.into()));
            Box::pin(async { Ok("u".into()) })
        }

        fn store_assistant_message<'a>(
            &'a self,
            _conversation_id: &'a str,
            _participant: Option<&'a Participant>,
            answer: StoredAnswer<'a>,
            _error: Option<&'a str>,
        ) -> Future<'a, Option<String>> {
            self.0.lock().unwrap().push(("assistant".into(), answer.text.into()));
            Box::pin(async { Ok(Some("a".into())) })
        }

        fn latest_conversation_messages<'a>(
            &'a self,
            _conversation_id: &'a str,
            _limit: usize,
        ) -> Future<'a, Vec<Message>> {
            let messages = self
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|(role, text)| {
                    if role == "user" {
                        Message::user(text.clone())
                    } else {
                        Message::assistant(text.clone())
                    }
                })
                .collect();
            Box::pin(async { Ok(messages) })
        }

        fn store_approval_results<'a>(
            &'a self,
            _conversation_id: &'a str,
            _results: &'a [laravel_ai::data::ToolResult],
        ) -> Future<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    struct MemoryProvider(MemoryStore);

    impl laravel::foundation::ServiceProvider for MemoryProvider {
        fn register(&self, app: &mut laravel::container::Registrar) {
            app.instance(ConversationStoreBinding::new(self.0.clone()));
        }
    }

    #[derive(Default)]
    struct Coach {
        conversation: ConversationState,
    }

    impl Agent for Coach {
        fn instructions(&self) -> String {
            "Coach.".into()
        }

        fn conversation(&self) -> Option<&ConversationState> {
            Some(&self.conversation)
        }
    }

    static STORE: std::sync::LazyLock<MemoryStore> = std::sync::LazyLock::new(MemoryStore::default);

    fn create() -> Application {
        Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_envs([("OPENAI_API_KEY", "sk-openai")])
            .with_providers(|providers| {
                providers.add(AiServiceProvider);
                providers.add(MemoryProvider(STORE.clone()));
            })
            .create()
    }

    #[laravel::test(app = create)]
    async fn a_bound_store_keeps_the_conversation(_app: Application) -> laravel::Result<()> {
        let _fake = Coach::fake(["Hi there."]);

        let response = Coach::default()
            .for_participant(Participant::new("user", 1))
            .prompt("Hello")
            .await?;

        assert_eq!(response.conversation_id.as_deref(), Some("memory"));
        assert_eq!(
            *STORE.0.lock().unwrap(),
            [
                ("user".to_owned(), "Hello".to_owned()),
                ("assistant".to_owned(), "Hi there.".to_owned())
            ]
        );
        Ok(())
    }
}
