//! Reranking with Cohere, Jina, VoyageAI and OpenRouter, failover, events and the fake.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{ProviderFailedOver, Reranked};
use laravel_ai::reranking::{FakeRerankingResponse, RankedDocument};
use laravel_ai::{AiServiceProvider, Lab, Reranking};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("COHERE_API_KEY", "co-key"),
            ("VOYAGEAI_API_KEY", "voyage-key"),
            ("JINA_API_KEY", "jina-key"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
async fn cohere_reranks_by_default(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake().with(
        "api.cohere.com/v2/rerank",
        json!({
            "results": [{ "index": 1, "relevance_score": 0.9 }, { "index": 0, "relevance_score": 0.2 }],
            "meta": { "billed_units": { "search_units": 1 } },
        }),
    );

    let response = Reranking::of(["Cats purr.", "Rust is fast."])?
        .limit(Some(2))
        .rerank("programming")
        .await?;

    assert_eq!(response.first().unwrap().document, "Rust is fast.");
    assert_eq!(response.documents(), ["Rust is fast.", "Cats purr."]);
    assert_eq!(response.usage.search_units, Some(1.0));
    http.assert_sent(|request| {
        request.header("authorization") == Some("Bearer co-key")
            && request.data()
                == json!({ "model": "rerank-v4.0-pro", "query": "programming", "documents": ["Cats purr.", "Rust is fast."], "top_n": 2 })
    });
    events.assert_dispatched_where::<Reranked>(|event| event.prompt.contains("programming"));
    Ok(())
}

#[laravel::test(app = create)]
async fn voyage_uses_top_k_and_failover_works(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake()
        .with("api.jina.ai/*", client::response().status(503).body("busy"))
        .with(
            "api.voyageai.com/v1/rerank",
            json!({ "data": [{ "index": 0, "relevance_score": 0.5 }], "usage": { "total_tokens": 12 } }),
        );

    let response = Reranking::of(["A", "B"])?
        .limit(Some(1))
        .provider([Lab::Jina, Lab::VoyageAI])
        .rerank("a")
        .await?;

    assert_eq!(response.len(), 1);
    assert_eq!(response.usage.input_tokens, 12);
    http.assert_sent(|request| request.data()["top_k"] == 1);
    events.assert_dispatched_where::<ProviderFailedOver>(|event| event.provider == "jina");
    Ok(())
}

#[laravel::test(app = create)]
async fn documents_are_checked(_app: Application) {
    assert_eq!(
        Reranking::of(Vec::<String>::new()).unwrap_err().to_string(),
        "At least one document is required to rerank."
    );
    assert_eq!(
        Reranking::of(["ok", " "]).unwrap_err().to_string(),
        "Each document to rerank must be a non-blank string (index 1)."
    );
}

#[laravel::test(app = create)]
async fn reranking_is_faked(_app: Application) -> laravel::Result<()> {
    let _fake = Reranking::fake([FakeRerankingResponse::from(vec![RankedDocument {
        index: 1,
        document: "B".into(),
        score: 1.0,
    }])]);

    let first = Reranking::of(["A", "B"])?.rerank("b").await?;
    let random = Reranking::of(["A", "B", "C"])?.limit(Some(2)).rerank("c").await?;

    assert_eq!(first.documents(), ["B"]);
    assert_eq!(random.len(), 2);
    assert!((random.results[0].score - 1.0).abs() < f64::EPSILON);
    Reranking::assert_reranked(|prompt| prompt.contains("b") && prompt.documents_contain("A"));
    Reranking::assert_not_reranked(|prompt| prompt.contains("z"));
    Ok(())
}
