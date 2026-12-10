//! Embeddings: caching, failover, file inputs, the queue and the fake.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::embeddings::{EmbeddingInput, FakeEmbeddingsResponse};
use laravel_ai::events::{EmbeddingsGenerated, ProviderFailedOver};
use laravel_ai::files::Image;
use laravel_ai::{AiServiceProvider, Embeddings, Lab};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("OPENAI_API_KEY", "sk-openai"),
            ("GEMINI_API_KEY", "gemini-key"),
            ("CACHE_STORE", "memory"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn openai_vectors(vectors: &[[f64; 2]]) -> serde_json::Value {
    json!({
        "data": vectors.iter().enumerate().map(|(index, vector)| json!({ "index": index, "embedding": vector })).collect::<Vec<_>>(),
        "usage": { "prompt_tokens": 4 },
    })
}

#[laravel::test(app = create)]
async fn embeddings_are_cached_per_input(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/embeddings",
        client::sequence()
            .push(client::response().json(openai_vectors(&[[0.1, 0.2], [0.3, 0.4]])))
            .push(client::response().json(openai_vectors(&[[0.5, 0.6]]))),
    );

    let first = Embeddings::for_inputs(["alpha", "beta"])
        .dimensions(2)
        .cache(None, None)
        .await?;
    let second = Embeddings::for_inputs(["beta", "gamma", "alpha"])
        .dimensions(2)
        .cache(None, None)
        .await?;

    assert_eq!(first.embeddings, vec![vec![0.1, 0.2], vec![0.3, 0.4]]);
    assert_eq!(second.embeddings, vec![vec![0.3, 0.4], vec![0.5, 0.6], vec![0.1, 0.2]]);
    http.assert_sent_count(2);
    http.assert_sent(|request| request.data()["input"] == json!(["gamma"]));
    Ok(())
}

#[laravel::test(app = create)]
async fn shared_caching_caches_the_whole_response(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.openai.com/v1/embeddings", openai_vectors(&[[1.0, 0.0]]));

    let first = Embeddings::for_inputs(["same"])
        .dimensions(2)
        .cache(Some(60), Some(false))
        .await?;
    let second = Embeddings::for_inputs(["same"])
        .dimensions(2)
        .cache(Some(60), Some(false))
        .await?;
    let uncached = Embeddings::for_inputs(["same"])
        .dimensions(2)
        .cache(Some(0), None)
        .await?;

    assert_eq!(first.embeddings, second.embeddings);
    assert_eq!(second.usage.input_tokens, 0);
    assert_eq!(uncached.usage.input_tokens, 4);
    http.assert_sent_count(2);
    Ok(())
}

#[laravel::test(app = create)]
async fn embeddings_fail_over_and_take_files_on_gemini(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake()
        .with("api.openai.com/*", client::response().status(503).body("busy"))
        .with(
            "generativelanguage.googleapis.com/v1beta/models/gemini-embedding-2:batchEmbedContents",
            json!({ "embeddings": [{ "values": [0.1] }, { "values": [0.2] }] }),
        );

    let response = Embeddings::for_inputs(["a cat", "a dog"])
        .dimensions(1)
        .provider([
            (Lab::OpenAI, "text-embedding-3-small"),
            (Lab::Gemini, "gemini-embedding-2"),
        ])
        .await?;
    let files = Embeddings::for_inputs([
        EmbeddingInput::from("a cat"),
        EmbeddingInput::from(Image::from_base64("iVBORw0KGgo=", Some("image/png"))),
    ])
    .dimensions(1)
    .provider(Lab::Gemini)
    .model("gemini-embedding-2")
    .await?;
    let refused = Embeddings::for_inputs([EmbeddingInput::from(Image::from_base64(
        "iVBORw0KGgo=",
        Some("image/png"),
    ))])
    .provider(Lab::OpenAI)
    .await
    .unwrap_err();

    assert_eq!(response.embeddings, vec![vec![0.1], vec![0.2]]);
    assert_eq!(files.len(), 2);
    assert_eq!(
        refused.to_string(),
        "Provider [openai] only supports text embeddings inputs."
    );
    events.assert_dispatched_where::<ProviderFailedOver>(|event| event.provider == "openai");
    events.assert_dispatched_where::<EmbeddingsGenerated>(|event| event.provider == "gemini");
    http.assert_sent(|request| {
        request.data()["requests"][1]["content"]["parts"][0]
            == json!({ "inlineData": { "mimeType": "image/png", "data": "iVBORw0KGgo=" } })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn inputs_are_checked(_app: Application) {
    let error = Embeddings::for_inputs(["ok", " "]).await.unwrap_err();
    assert_eq!(error.to_string(), "The input at index 1 must be a non-blank string.");
    let error = Embeddings::for_inputs(Vec::<String>::new()).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "At least one input is required to generate embeddings."
    );
}

#[laravel::test(app = create)]
async fn embeddings_are_faked_and_queued(_app: Application) -> laravel::Result<()> {
    let _fake = Embeddings::fake_with_responses([FakeEmbeddingsResponse::from(vec![vec![9.0, 9.0]])]);

    let given = Embeddings::for_inputs(["first"]).await?;
    let random = Embeddings::for_inputs(["second"]).dimensions(3).await?;
    Embeddings::for_inputs(["queued text"]).queue().await?;

    assert_eq!(given.embeddings, vec![vec![9.0, 9.0]]);
    assert_eq!(random.embeddings[0].len(), 3);
    Embeddings::assert_generated(|prompt| prompt.contains("second") && prompt.dimensions == 3);
    Embeddings::assert_queued(|prompt| prompt.contains("queued"));
    Ok(())
}

#[laravel::test(app = create)]
async fn a_model_needs_dimensions_unless_the_provider_picks_them(_app: Application) {
    let _http = laravel::http::client::fake().with("*", serde_json::json!({}));

    let error = Embeddings::for_inputs(["Napa"])
        .provider("openai")
        .model("text-embedding-3-large")
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Dimensions must be provided when model is specified."
    );
}
