//! Embeddings with Cohere, Jina and VoyageAI.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::embeddings::EmbeddingInput;
use laravel_ai::files::Image;
use laravel_ai::{AiServiceProvider, Embeddings};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("COHERE_API_KEY", "co"),
            ("JINA_API_KEY", "ji"),
            ("VOYAGEAI_API_KEY", "vo"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
async fn cohere_jina_and_voyage_embed_text(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "api.cohere.com/v2/embed",
            json!({ "embeddings": { "float": [[0.1, 0.2]] }, "meta": { "billed_units": { "input_tokens": 2 } } }),
        )
        .with(
            "api.jina.ai/v1/embeddings",
            json!({ "data": [{ "embedding": [0.3] }], "usage": { "total_tokens": 1 } }),
        )
        .with(
            "api.voyageai.com/v1/embeddings",
            json!({ "data": [{ "embedding": [0.4] }], "usage": { "total_tokens": 1 } }),
        );

    let cohere = Embeddings::for_inputs(["a"]).provider("cohere").await?;
    let jina = Embeddings::for_inputs(["b"]).provider("jina").await?;
    let voyage = Embeddings::for_inputs(["c"]).provider("voyageai").await?;

    assert_eq!(cohere.embeddings, vec![vec![0.1, 0.2]]);
    assert_eq!(cohere.usage.input_tokens, 2);
    assert_eq!(jina.embeddings, vec![vec![0.3]]);
    assert_eq!(voyage.embeddings, vec![vec![0.4]]);
    http.assert_sent(|request| {
        request.data() == json!({ "input_type": "search_document", "embedding_types": ["float"], "model": "embed-v4.0", "texts": ["a"] })
    });
    http.assert_sent(|request| {
        request.data() == json!({ "task": "retrieval.passage", "model": "jina-embeddings-v4", "input": [{ "text": "b" }], "dimensions": 2048 })
    });
    http.assert_sent(|request| {
        request.data() == json!({ "model": "voyage-4", "input": ["c"], "output_dimension": 1024 })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn voyage_multimodal_embeddings(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.voyageai.com/v1/multimodalembeddings",
        json!({ "data": [{ "embedding": [1.0] }, { "embedding": [2.0] }], "usage": { "total_tokens": 9 } }),
    );

    let response = Embeddings::for_inputs([
        EmbeddingInput::from("a cat"),
        EmbeddingInput::from(Image::from_base64("iVBORw0KGgo=", Some("image/png"))),
    ])
    .provider("voyageai")
    .model("voyage-multimodal-3.5")
    .dimensions(1024)
    .await?;

    assert_eq!(response.embeddings, vec![vec![1.0], vec![2.0]]);
    http.assert_sent(|request| {
        request.data()["inputs"][1]
            == json!({ "content": [{ "type": "image_base64", "image_base64": "data:image/png;base64,iVBORw0KGgo=" }] })
            && request.data()["output_dimension"] == 1024
    });

    let error = Embeddings::for_inputs([EmbeddingInput::from(Image::from_base64(
        "iVBORw0KGgo=",
        Some("image/png"),
    ))])
    .provider("voyageai")
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Model [voyage-4] does not support Voyage AI image embeddings. Use [voyage-multimodal-3.5] or [voyage-multimodal-3]."
    );
    Ok(())
}
