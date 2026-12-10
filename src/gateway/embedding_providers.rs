//! The embeddings of Cohere, Jina and VoyageAI: `CohereGateway`, `JinaGateway` and
//! `VoyageAiGateway::generateEmbeddings()`.

use base64::Engine;
use serde_json::{Map, Value, json};

use super::{DEFAULT_ERROR_HANDLING, client, json_body, send};
use crate::data::{Meta, Usage};
use crate::embeddings::{EmbeddingInput, EmbeddingsResponse};
use crate::error::AiError;
use crate::files::{FileKind, FileSource};
use crate::lab::Provider;

fn request(provider: &Provider, default_url: &str, timeout: u64) -> laravel::http::client::PendingRequest {
    let url = provider.config().url.clone().unwrap_or_else(|| default_url.to_owned());
    let key = provider.config().key.clone().unwrap_or_default();
    client(
        provider,
        url.trim_end_matches('/'),
        vec![("Authorization".into(), format!("Bearer {key}"))],
        timeout,
    )
}

fn texts(inputs: &[EmbeddingInput]) -> Vec<Value> {
    inputs
        .iter()
        .map(|input| match input {
            EmbeddingInput::Text(text) => json!(text),
            EmbeddingInput::File(file) => file.to_array(),
        })
        .collect()
}

fn vectors(items: &[Value]) -> Vec<Vec<f64>> {
    items
        .iter()
        .map(|item| {
            item.as_array()
                .map(|values| values.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default()
        })
        .collect()
}

fn plucked(data: &Value) -> Vec<Vec<f64>> {
    let items: Vec<Value> = data["data"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| item["embedding"].clone())
        .collect();
    vectors(&items)
}

#[allow(clippy::too_many_arguments)]
async fn post(
    provider: &Provider,
    default_url: &str,
    path: &str,
    timeout: u64,
    body: Value,
    headers: &[(String, String)],
) -> laravel::Result<Value> {
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        let mut request = request(provider, default_url, timeout).post(path).json(&body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
    })
    .await?;
    json_body(&response)
}

/// `CohereGateway::generateEmbeddings()`.
pub(crate) async fn cohere(
    provider: &Provider,
    model: &str,
    inputs: &[EmbeddingInput],
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    let mut body = Map::new();
    body.insert("input_type".into(), json!("search_document"));
    body.insert("embedding_types".into(), json!(["float"]));
    body.extend(options.clone());
    body.insert("model".into(), json!(model));
    body.insert("texts".into(), Value::Array(texts(inputs)));
    let data = post(
        provider,
        "https://api.cohere.com/v2",
        "/embed",
        timeout,
        Value::Object(body),
        headers,
    )
    .await?;
    // `parseCohereEmbeddings()`: a list of vectors, or an object keyed by type.
    let embeddings = match &data["embeddings"] {
        Value::Array(items) => vectors(items),
        Value::Object(types) => match types.get("float") {
            Some(Value::Array(items)) => vectors(items),
            _ => {
                let names: Vec<&str> = types.keys().map(String::as_str).collect();
                return Err(laravel::Error::msg(format!(
                    "Cohere returned [{}] embeddings, but only float embeddings are supported.",
                    names.join(", ")
                )));
            }
        },
        _ => Vec::new(),
    };
    Ok(EmbeddingsResponse {
        embeddings,
        usage: Usage::new(data["meta"]["billed_units"]["input_tokens"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}

/// `JinaGateway::generateEmbeddings()`.
pub(crate) async fn jina(
    provider: &Provider,
    model: &str,
    inputs: &[EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    let mut body = Map::new();
    body.insert("task".into(), json!("retrieval.passage"));
    body.extend(options.clone());
    body.insert("model".into(), json!(model));
    let input: Vec<Value> = inputs
        .iter()
        .map(|input| json!({ "text": input.text().unwrap_or_default() }))
        .collect();
    body.insert("input".into(), Value::Array(input));
    body.insert("dimensions".into(), json!(dimensions));
    let data = post(
        provider,
        "https://api.jina.ai/v1",
        "/embeddings",
        timeout,
        Value::Object(body),
        headers,
    )
    .await?;
    Ok(EmbeddingsResponse {
        embeddings: plucked(&data),
        usage: Usage::new(data["usage"]["total_tokens"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}

const VOYAGE_URL: &str = "https://api.voyageai.com/v1";

fn is_voyage_multimodal(model: &str) -> bool {
    matches!(model, "voyage-multimodal-3.5" | "voyage-multimodal-3")
}

/// `VoyageAiGateway::generateEmbeddings()`, and the multimodal endpoint for multimodal models
/// or non-text inputs.
pub(crate) async fn voyage(
    provider: &Provider,
    model: &str,
    inputs: &[EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    if is_voyage_multimodal(model) || inputs.iter().any(|input| input.text().is_none()) {
        return voyage_multimodal(provider, model, inputs, dimensions, timeout, options, headers).await;
    }
    let mut body = options.clone();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), Value::Array(texts(inputs)));
    body.insert("output_dimension".into(), json!(dimensions));
    let data = post(
        provider,
        VOYAGE_URL,
        "/embeddings",
        timeout,
        Value::Object(body),
        headers,
    )
    .await?;
    Ok(EmbeddingsResponse {
        embeddings: plucked(&data),
        usage: Usage::new(data["usage"]["total_tokens"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}

#[allow(clippy::too_many_arguments)]
async fn voyage_multimodal(
    provider: &Provider,
    model: &str,
    inputs: &[EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    if model == "voyage-multimodal-3" && dimensions != 1024 {
        return Err(AiError::InvalidArgument(
            "Model [voyage-multimodal-3] only supports 1024 dimension embeddings. Use [voyage-multimodal-3.5] for other dimensions.".into(),
        )
        .into());
    }
    // `validateMultimodalEmbeddingInputSources()`: URLs or base64, not both.
    let mut source: Option<&str> = None;
    for input in inputs {
        let EmbeddingInput::File(file) = input else { continue };
        let this = match (&file.kind, &file.source) {
            (FileKind::Image | FileKind::Video, FileSource::Remote { .. }) => "url",
            (FileKind::Image | FileKind::Video, FileSource::Provider { .. }) => continue,
            (FileKind::Image | FileKind::Video, _) => "base64",
            _ => continue,
        };
        if source.is_some_and(|source| source != this) {
            return Err(AiError::InvalidArgument(
                "Voyage AI multimodal embeddings inputs must use either URL media or base64 media exclusively.".into(),
            )
            .into());
        }
        source = Some(this);
    }
    let mut mapped = Vec::new();
    for input in inputs {
        let content = match input {
            EmbeddingInput::Text(text) => json!({ "type": "text", "text": text }),
            EmbeddingInput::File(file) => match (&file.kind, &file.source) {
                (FileKind::Image, FileSource::Remote { url }) => json!({ "type": "image_url", "image_url": url }),
                (FileKind::Video, FileSource::Remote { url }) => json!({ "type": "video_url", "video_url": url }),
                (
                    FileKind::Image | FileKind::Video,
                    FileSource::Base64 { .. } | FileSource::Local { .. } | FileSource::Stored { .. },
                ) => {
                    let bytes = file.content().await?;
                    let video = file.kind == FileKind::Video;
                    let mime = file
                        .mime_type(Some(&bytes))
                        .unwrap_or_else(|| if video { "video/mp4" } else { "image/png" }.to_owned());
                    let data = format!(
                        "data:{mime};base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(&bytes)
                    );
                    if video {
                        json!({ "type": "video_base64", "video_base64": data })
                    } else {
                        json!({ "type": "image_base64", "image_base64": data })
                    }
                }
                _ => {
                    return Err(AiError::InvalidArgument(
                        "Unsupported Voyage AI multimodal embeddings input type [file]".into(),
                    )
                    .into());
                }
            },
        };
        mapped.push(json!({ "content": [content] }));
    }
    let mut body = options.clone();
    body.insert("model".into(), json!(model));
    body.insert("inputs".into(), Value::Array(mapped));
    if model != "voyage-multimodal-3" {
        body.insert("output_dimension".into(), json!(dimensions));
    }
    let data = post(
        provider,
        VOYAGE_URL,
        "/multimodalembeddings",
        timeout,
        Value::Object(body),
        headers,
    )
    .await?;
    Ok(EmbeddingsResponse {
        embeddings: plucked(&data),
        usage: Usage::new(
            data["usage"]["total_tokens"]
                .as_u64()
                .or_else(|| data["total_tokens"].as_u64())
                .unwrap_or(0),
            0,
        ),
        meta: Meta::new(provider.name(), model),
    })
}
