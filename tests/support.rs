//! PHP's `Str`, `Stringable` and `Collection` macros: summarize, decide, toEmbeddings, toAudio,
//! and rerank.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::classification::{Answer, FakeClassificationResponse};
use laravel_ai::embeddings::FakeEmbeddingsResponse;
use laravel_ai::reranking::{FakeRerankingResponse, RankedDocument};
use laravel_ai::support::{AiCollection, AiStr, SummarizeAgent};
use laravel_ai::{Agent, AiServiceProvider, Classification, Embeddings, Reranking};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
async fn text_is_summarized_with_the_cheapest_model(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Short." }] }], "usage": {} }),
    );

    let summary = "A long article.".summarize(1).await?;

    assert_eq!(summary, "Short.");
    assert_eq!(
        SummarizeAgent::new(1).instructions(),
        "Summarize the given text in no more than 1 sentence. Respond with only the summary and nothing else."
    );
    http.assert_sent(|request| {
        request.data()["model"] == "gpt-6-luna" && request.data().to_string().contains("no more than 1 sentence.")
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn decisions_are_yes_or_no_questions(_app: Application) -> laravel::Result<()> {
    let _fake = Classification::fake([
        FakeClassificationResponse::from(vec![("decision", Answer::Boolean { probability: 0.9 })]),
        FakeClassificationResponse::from(vec![("decision", Answer::Boolean { probability: 0.6 })]),
    ]);

    assert!("Buy now!!!".decide("Is this spam?").await?);
    assert!(!"Buy now".decide("Is this spam?").threshold(0.8).await?);
    Ok(())
}

#[laravel::test(app = create)]
async fn collections_pick_an_item(_app: Application) -> laravel::Result<()> {
    let _fake = Classification::fake_using(|_| {
        let mut probabilities = Map::new();
        probabilities.insert("billing".into(), json!(0.8));
        probabilities.insert("tech".into(), json!(0.2));
        Some(FakeClassificationResponse::from(vec![(
            "decision",
            Answer::Choice {
                choice: "billing".into(),
                probabilities,
                confidence: Some(0.8),
            },
        )]))
    });

    let teams = [("billing", 1), ("tech", 2)];
    let team = teams
        .decide("Which team?", "My invoice is wrong", |team| team.0.to_owned())
        .await?;

    assert_eq!(team, Some(("billing", 1)));
    Ok(())
}

#[laravel::test(app = create)]
async fn text_becomes_an_embedding(_app: Application) -> laravel::Result<()> {
    let _fake = Embeddings::fake_with_responses([FakeEmbeddingsResponse::from(vec![vec![0.5, 0.25]])]);

    assert_eq!("Napa".to_embeddings().await?, vec![0.5, 0.25]);
    Ok(())
}

#[laravel::test(app = create)]
async fn collections_are_reranked(_app: Application) -> laravel::Result<()> {
    let _fake = Reranking::fake([FakeRerankingResponse::from(vec![RankedDocument {
        index: 1,
        document: "Rust".into(),
        score: 0.9,
    }])]);

    let posts = [("cats", "Cats purr."), ("rust", "Rust")];
    let ranked = posts.rerank(|post| post.1.to_owned(), "programming").limit(1).await?;

    assert_eq!(ranked, vec![("rust", "Rust")]);
    Ok(())
}
