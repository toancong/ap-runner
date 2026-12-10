//! Images, audio and transcriptions: `Laravel\Ai\Image`, `Audio` and `Transcription`, their
//! pending generations, prompts, responses, events, queued jobs and fakes.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config;
use crate::data::{Meta, TextUsage, Usage};
use crate::error::AiError;
use crate::events;
use crate::files::{File, FileKind, FileSource};
use crate::lab::{Provider, Providers};
use crate::queued::{Callbacks, QueuedResponse};
use crate::testing;

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Builds options or headers for a provider.
pub type BuildFor = Arc<dyn Fn(&Provider) -> Map<String, Value> + Send + Sync>;

// ---------------------------------------------------------------------------------------------
// Provider options and headers
// ---------------------------------------------------------------------------------------------

/// Options or headers for the request, the same for every provider or built for each one:
/// `withProviderOptions()` and `withHeaders()` with an array or a closure.
#[derive(Clone, Default)]
pub enum PerProvider {
    /// None.
    #[default]
    None,
    /// The same for every provider.
    Fixed(Map<String, Value>),
    /// Built for each provider.
    Using(BuildFor),
}

impl std::fmt::Debug for PerProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => formatter.write_str("None"),
            Self::Fixed(map) => formatter.debug_tuple("Fixed").field(map).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl PerProvider {
    pub(crate) fn resolve(&self, provider: &Provider) -> Map<String, Value> {
        match self {
            Self::None => Map::new(),
            Self::Fixed(map) => map.clone(),
            Self::Using(build) => build(provider),
        }
    }

    /// `queuedProviderOptions()`: only options given as they are go to the queue.
    fn queued(&self) -> Map<String, Value> {
        match self {
            Self::Fixed(map) => map.clone(),
            _ => Map::new(),
        }
    }
}

impl From<Map<String, Value>> for PerProvider {
    fn from(map: Map<String, Value>) -> Self {
        Self::Fixed(map)
    }
}

impl<F: Fn(&Provider) -> Map<String, Value> + Send + Sync + 'static> From<F> for PerProvider {
    fn from(build: F) -> Self {
        Self::Using(Arc::new(build))
    }
}

pub(crate) fn headers_of(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .map(|(name, value)| {
            (
                name.clone(),
                value.as_str().map_or_else(|| value.to_string(), str::to_owned),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------------------------

/// What a faked generation returns: base64 image or audio, a transcription's text, a whole
/// response, or a function of the prompt that returns one of those, or `None` for a fake one.
pub enum FakeMediaResponse<P, R> {
    /// Base64 content, or the text of a transcription.
    Content(String),
    /// A whole response.
    Response(R),
    /// A function of the prompt: a closure in PHP's list of fake responses.
    Using(Respond<P, R>),
}

impl<P, R: Clone> Clone for FakeMediaResponse<P, R> {
    fn clone(&self) -> Self {
        match self {
            Self::Content(content) => Self::Content(content.clone()),
            Self::Response(response) => Self::Response(response.clone()),
            Self::Using(respond) => Self::Using(Arc::clone(respond)),
        }
    }
}

impl<P, R: std::fmt::Debug> std::fmt::Debug for FakeMediaResponse<P, R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Content(content) => formatter.debug_tuple("Content").field(content).finish(),
            Self::Response(response) => formatter.debug_tuple("Response").field(response).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl<P, R> FakeMediaResponse<P, R> {
    /// A response built from the prompt; `None` gives a fake one.
    pub fn using(respond: impl Fn(&P) -> Option<Self> + Send + Sync + 'static) -> Self {
        Self::Using(Arc::new(respond))
    }
}

impl<P, R> From<&str> for FakeMediaResponse<P, R> {
    fn from(content: &str) -> Self {
        Self::Content(content.to_owned())
    }
}

impl<P, R> From<String> for FakeMediaResponse<P, R> {
    fn from(content: String) -> Self {
        Self::Content(content)
    }
}

impl From<ImageResponse> for FakeMediaResponse<ImagePrompt, ImageResponse> {
    fn from(response: ImageResponse) -> Self {
        Self::Response(response)
    }
}

impl From<AudioResponse> for FakeMediaResponse<AudioPrompt, AudioResponse> {
    fn from(response: AudioResponse) -> Self {
        Self::Response(response)
    }
}

impl From<TranscriptionResponse> for FakeMediaResponse<TranscriptionPrompt, TranscriptionResponse> {
    fn from(response: TranscriptionResponse) -> Self {
        Self::Response(response)
    }
}

/// A fake response of [`Image::fake`].
pub type FakeImageResponse = FakeMediaResponse<ImagePrompt, ImageResponse>;
/// A fake response of [`Audio::fake`].
pub type FakeAudioResponse = FakeMediaResponse<AudioPrompt, AudioResponse>;
/// A fake response of [`Transcription::fake`].
pub type FakeTranscriptionResponse = FakeMediaResponse<TranscriptionPrompt, TranscriptionResponse>;

/// A function that answers a faked prompt.
pub type Respond<P, R> = Arc<dyn Fn(&P) -> Option<FakeMediaResponse<P, R>> + Send + Sync>;

enum Responses<P, R> {
    List(Vec<FakeMediaResponse<P, R>>),
    Using(Respond<P, R>),
}

/// A fake gateway: `FakeImageGateway`, `FakeAudioGateway` and `FakeTranscriptionGateway`.
struct FakeGateway<P, R> {
    responses: Responses<P, R>,
    index: usize,
    prevent_stray: bool,
}

impl<P, R: Clone> FakeGateway<P, R> {
    /// `nextResponse()`: the next response, or `None` when there's none left.
    fn next(&mut self, prompt: &P) -> Option<FakeMediaResponse<P, R>> {
        let response = match &self.responses {
            Responses::List(list) => list.get(self.index).cloned(),
            Responses::Using(respond) => respond(prompt),
        };
        self.index += 1;
        // `marshalResponse()`: a closure gives the response.
        let mut response = response;
        while let Some(FakeMediaResponse::Using(respond)) = response {
            response = respond(prompt);
        }
        response
    }
}

/// One medium's fake gateway and recorded generations: `InteractsWithFakeImages` and the others.
struct Recorded<P, Q, R> {
    gateway: Option<FakeGateway<P, R>>,
    generated: Vec<P>,
    queued: Vec<Q>,
}

impl<P, Q, R> Default for Recorded<P, Q, R> {
    fn default() -> Self {
        Self {
            gateway: None,
            generated: Vec::new(),
            queued: Vec::new(),
        }
    }
}

/// The media fakes of one application.
#[derive(Default)]
pub(crate) struct MediaFakes {
    images: Recorded<ImagePrompt, QueuedImagePrompt, ImageResponse>,
    audio: Recorded<AudioPrompt, QueuedAudioPrompt, AudioResponse>,
    transcriptions: Recorded<TranscriptionPrompt, QueuedTranscriptionPrompt, TranscriptionResponse>,
}

fn with_fakes<T>(change: impl FnOnce(&mut MediaFakes) -> T) -> T {
    testing::state().with(|state| change(&mut state.media))
}

fn in_app() -> bool {
    laravel::context::Context::current().is_some()
}

macro_rules! fake_handle {
    ($(#[$doc:meta])* $handle:ident, $field:ident, $prevent:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy)]
        pub struct $handle;

        impl $handle {
            /// Whether a generation without a fake response left fails instead of returning a
            /// fake one.
            #[must_use]
            pub fn $prevent(self, prevent: bool) -> Self {
                with_fakes(|fakes| {
                    if let Some(gateway) = &mut fakes.$field.gateway {
                        gateway.prevent_stray = prevent;
                    }
                });
                self
            }
        }
    };
}

fake_handle!(
    /// Faked image generation: `FakeImageGateway`.
    ImageFake,
    images,
    prevent_stray_images
);
fake_handle!(
    /// Faked audio generation: `FakeAudioGateway`.
    AudioFake,
    audio,
    prevent_stray_audio
);
fake_handle!(
    /// Faked transcriptions: `FakeTranscriptionGateway`.
    TranscriptionFake,
    transcriptions,
    prevent_stray_transcriptions
);

macro_rules! assertions {
    ($type:ident, $field:ident, $prompt:ty, $queued:ty, $response:ty, $fake:ident, $noun:literal) => {
        impl $type {
            /// Fakes the generations of the running application, answered with `responses` in
            /// order, then with fake ones: `fake([...])`.
            pub fn fake<T: Into<FakeMediaResponse<$prompt, $response>>>(
                responses: impl IntoIterator<Item = T>,
            ) -> $fake {
                Self::fake_with(Responses::List(responses.into_iter().map(Into::into).collect()))
            }

            /// Fakes the generations, answered by `respond`, or with a fake response for `None`:
            /// `fake(fn ($prompt) => ...)`.
            pub fn fake_using(
                respond: impl Fn(&$prompt) -> Option<FakeMediaResponse<$prompt, $response>> + Send + Sync + 'static,
            ) -> $fake {
                Self::fake_with(Responses::Using(Arc::new(respond)))
            }

            fn fake_with(responses: Responses<$prompt, $response>) -> $fake {
                with_fakes(|fakes| {
                    fakes.$field.gateway = Some(FakeGateway {
                        responses,
                        index: 0,
                        prevent_stray: false,
                    });
                });
                $fake
            }

            /// Whether the generations are faked: `isFaked()`.
            pub fn is_faked() -> bool {
                in_app() && with_fakes(|fakes| fakes.$field.gateway.is_some())
            }

            fn generated() -> Vec<$prompt> {
                with_fakes(|fakes| fakes.$field.generated.clone())
            }

            fn queued() -> Vec<$queued> {
                with_fakes(|fakes| fakes.$field.queued.clone())
            }

            /// Asserts a generation matched: `assertGenerated()`.
            ///
            /// # Panics
            ///
            /// Panics when none did.
            #[track_caller]
            pub fn assert_generated(matches: impl Fn(&$prompt) -> bool) {
                assert!(
                    Self::generated().iter().any(matches),
                    concat!("An expected ", $noun, " generation was not recorded.")
                );
            }

            /// Asserts no generation matched: `assertNotGenerated()`.
            ///
            /// # Panics
            ///
            /// Panics when one did.
            #[track_caller]
            pub fn assert_not_generated(matches: impl Fn(&$prompt) -> bool) {
                assert!(
                    !Self::generated().iter().any(matches),
                    concat!("An unexpected ", $noun, " generation was recorded.")
                );
            }

            /// Asserts nothing was generated: `assertNothingGenerated()`.
            ///
            /// # Panics
            ///
            /// Panics when something was.
            #[track_caller]
            pub fn assert_nothing_generated() {
                assert!(
                    Self::generated().is_empty(),
                    concat!("Unexpected ", $noun, " generations were recorded.")
                );
            }

            /// Asserts a queued generation matched: `assertQueued()`.
            ///
            /// # Panics
            ///
            /// Panics when none did.
            #[track_caller]
            pub fn assert_queued(matches: impl Fn(&$queued) -> bool) {
                assert!(
                    Self::queued().iter().any(matches),
                    concat!("An expected queued ", $noun, " generation was not recorded.")
                );
            }

            /// Asserts no queued generation matched: `assertNotQueued()`.
            ///
            /// # Panics
            ///
            /// Panics when one did.
            #[track_caller]
            pub fn assert_not_queued(matches: impl Fn(&$queued) -> bool) {
                assert!(
                    !Self::queued().iter().any(matches),
                    concat!("An unexpected queued ", $noun, " generation was recorded.")
                );
            }

            /// Asserts nothing was queued: `assertNothingQueued()`.
            ///
            /// # Panics
            ///
            /// Panics when something was.
            #[track_caller]
            pub fn assert_nothing_queued() {
                assert!(
                    Self::queued().is_empty(),
                    concat!("Unexpected queued ", $noun, " generations were recorded.")
                );
            }
        }
    };
}

/// Runs a generation on each provider in turn, the next after a failoverable error, which
/// dispatches `ProviderFailedOver`, and fails with the last error: PHP's `generate()` loop.
pub(crate) async fn with_failover<T, F, Fut>(providers: Providers, default: String, run: F) -> laravel::Result<T>
where
    F: Fn(Provider, Option<String>) -> Fut,
    Fut: Future<Output = Result<T, (laravel::Error, String)>>,
{
    let providers = if providers.is_empty() {
        Providers::from(default)
    } else {
        providers
    };
    let config = config::current();
    let mut last = None;
    for (name, model) in providers.0 {
        let provider = Provider::named(&config, &name);
        match run(provider.clone(), model).await {
            Ok(value) => return Ok(value),
            Err((error, model)) if error.downcast_ref::<AiError>().is_some_and(AiError::is_failoverable) => {
                events::dispatch(events::ProviderFailedOver {
                    provider: provider.name().to_owned(),
                    model,
                    error: error.to_string(),
                })
                .await?;
                last = Some(error);
            }
            Err((error, _)) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| AiError::Unsupported("No AI providers were given.".into()).into()))
}

pub(crate) fn unsupported(provider: &Provider, what: &str) -> laravel::Error {
    AiError::Unsupported(format!(
        "Provider [{}] (driver [{}]) does not support {what} in this release of laravel-ai.",
        provider.name(),
        provider.driver()
    ))
    .into()
}

/// `Storable::storeAs()`: puts `content` at `path`/`name` on a disk, or at `path` without a
/// name, and returns where.
async fn store_content(
    content: Vec<u8>,
    path: &str,
    name: Option<&str>,
    disk: Option<&str>,
) -> laravel::Result<String> {
    let (directory, name) = match name {
        Some(name) => (path, name),
        None => ("", path),
    };
    let path = format!("{directory}/{name}").trim_matches('/').to_owned();
    let disk = match disk {
        Some(disk) => laravel::storage::disk(disk)?,
        None => laravel::storage::default_disk()?,
    };
    disk.put(&path, content).await?;
    Ok(path)
}

fn decode(base64: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(base64)
        .unwrap_or_default()
}

/// Laravel's `e()`.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#039;")
}

macro_rules! storable {
    ($type:ty) => {
        impl $type {
            /// Stores the content under a random name in the `path` directory, and returns
            /// where: `store()`.
            ///
            /// # Errors
            ///
            /// Fails when the disk fails.
            pub async fn store(&self, path: &str, disk: Option<&str>) -> laravel::Result<String> {
                store_content(self.content(), path, Some(&self.random_storage_name()), disk).await
            }

            /// Stores the content as `name` in the `path` directory, or at `path` without a
            /// name, and returns where: `storeAs()`.
            ///
            /// # Errors
            ///
            /// Fails when the disk fails.
            pub async fn store_as(
                &self,
                path: &str,
                name: Option<&str>,
                disk: Option<&str>,
            ) -> laravel::Result<String> {
                store_content(self.content(), path, name, disk).await
            }
        }
    };
}

// ---------------------------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------------------------

/// A generated image, as base64: `GeneratedImage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedImage {
    /// The image as base64.
    pub image: String,
    /// The MIME type.
    pub mime: Option<String>,
    #[serde(skip)]
    storage_name: OnceLock<String>,
}

impl GeneratedImage {
    /// An image from base64 content.
    pub fn new(image: impl Into<String>, mime: Option<&str>) -> Self {
        Self {
            image: image.into(),
            mime: mime.map(str::to_owned),
            storage_name: OnceLock::new(),
        }
    }

    /// The MIME type, `image/png` when unknown: `mime()`.
    pub fn mime(&self) -> &str {
        self.mime
            .as_deref()
            .filter(|mime| !mime.is_empty())
            .unwrap_or("image/png")
    }

    /// The image's bytes: `content()`.
    pub fn content(&self) -> Vec<u8> {
        decode(&self.image)
    }

    fn random_storage_name(&self) -> String {
        self.storage_name
            .get_or_init(|| {
                let extension = match self.mime() {
                    "image/jpeg" => ".jpg",
                    "image/webp" => ".webp",
                    _ => ".png",
                };
                format!("{}{extension}", laravel::str::random(40))
            })
            .clone()
    }

    /// `toArray()`.
    pub fn to_array(&self) -> Value {
        serde_json::json!({ "image": self.image, "mime": self.mime })
    }
}

storable!(GeneratedImage);

/// Token usage of an image generation: `ImageUsage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUsage {
    /// The tokens, as of text.
    #[serde(flatten)]
    pub text: TextUsage,
    /// The input tokens of images.
    pub image_input_tokens: Option<u64>,
    /// The output tokens of generated images.
    pub image_output_tokens: Option<u64>,
}

/// Generated images: `ImageResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageResponse {
    /// The images.
    pub images: Vec<GeneratedImage>,
    /// The usage.
    pub usage: ImageUsage,
    /// The provider and model.
    pub meta: Meta,
}

impl ImageResponse {
    /// The first image: `firstImage()`.
    ///
    /// # Errors
    ///
    /// Fails when there is none: "The image response does not contain any images."
    pub fn first_image(&self) -> laravel::Result<&GeneratedImage> {
        self.images
            .first()
            .ok_or_else(|| AiError::Unsupported("The image response does not contain any images.".into()).into())
    }

    /// Stores the first image under a random name: `store()`.
    ///
    /// # Errors
    ///
    /// Fails without images or when the disk fails.
    pub async fn store(&self, path: &str, disk: Option<&str>) -> laravel::Result<String> {
        self.first_image()?.store(path, disk).await
    }

    /// Stores the first image: `storeAs()`.
    ///
    /// # Errors
    ///
    /// Fails without images or when the disk fails.
    pub async fn store_as(&self, path: &str, name: Option<&str>, disk: Option<&str>) -> laravel::Result<String> {
        self.first_image()?.store_as(path, name, disk).await
    }

    /// An `<img>` of the first image: `toHtml()`.
    ///
    /// # Errors
    ///
    /// Fails without images.
    pub fn to_html(&self, alt: &str) -> laravel::Result<String> {
        let image = self.first_image()?;
        Ok(format!(
            "<img src=\"data:{};base64,{}\" alt=\"{}\" />",
            escape(image.mime()),
            escape(&image.image),
            escape(alt)
        ))
    }

    /// The number of images: `count()`.
    pub fn len(&self) -> usize {
        self.images.len()
    }

    /// Whether there are no images.
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }
}

/// An image generation, as listeners and fakes see it: `ImagePrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct ImagePrompt {
    /// The prompt.
    pub prompt: String,
    /// The images to edit.
    pub attachments: Vec<File>,
    /// The size, such as `1:1`.
    pub size: Option<String>,
    /// The quality.
    pub quality: Option<String>,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: Option<u64>,
    /// The provider options.
    pub provider_options: Map<String, Value>,
}

/// A queued image generation: `QueuedImagePrompt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedImagePrompt {
    /// The prompt.
    pub prompt: String,
    /// The images to edit.
    pub attachments: Vec<File>,
    /// The size.
    pub size: Option<String>,
    /// The quality.
    pub quality: Option<String>,
    /// The providers and models, when given.
    pub providers: Option<Vec<(String, Option<String>)>>,
    /// The timeout in seconds.
    pub timeout: Option<u64>,
    /// The provider options given as they are.
    pub provider_options: Map<String, Value>,
}

macro_rules! image_prompt_helpers {
    ($type:ty) => {
        impl $type {
            /// Whether the prompt contains `text`: `contains()`.
            pub fn contains(&self, text: &str) -> bool {
                self.prompt.contains(text)
            }

            /// `isSquare()`.
            pub fn is_square(&self) -> bool {
                self.size.as_deref() == Some("1:1")
            }

            /// `isLandscape()`.
            pub fn is_landscape(&self) -> bool {
                self.size.as_deref() == Some("3:2")
            }

            /// `isPortrait()`.
            pub fn is_portrait(&self) -> bool {
                self.size.as_deref() == Some("2:3")
            }
        }
    };
}

image_prompt_helpers!(ImagePrompt);
image_prompt_helpers!(QueuedImagePrompt);

/// Image generation: `Laravel\Ai\Image`.
#[derive(Debug, Clone, Copy)]
pub struct Image;

impl Image {
    /// An image of a prompt: `Image::of()`.
    ///
    /// # Errors
    ///
    /// Fails for a blank prompt: "A prompt is required to generate an image."
    pub fn of(prompt: impl Into<String>) -> laravel::Result<PendingImageGeneration> {
        let prompt = prompt.into();
        if prompt.trim().is_empty() {
            return Err(AiError::InvalidArgument("A prompt is required to generate an image.".into()).into());
        }
        Ok(PendingImageGeneration {
            prompt,
            attachments: Vec::new(),
            size: None,
            quality: None,
            timeout: None,
            providers: Providers::default(),
            provider_options: PerProvider::None,
            headers: PerProvider::None,
        })
    }
}

assertions!(
    Image,
    images,
    ImagePrompt,
    QueuedImagePrompt,
    ImageResponse,
    ImageFake,
    "image"
);

/// An image generation: `PendingImageGeneration`.
#[derive(Debug, Clone)]
pub struct PendingImageGeneration {
    prompt: String,
    attachments: Vec<File>,
    size: Option<String>,
    quality: Option<String>,
    timeout: Option<u64>,
    providers: Providers,
    provider_options: PerProvider,
    headers: PerProvider,
}

/// The builder methods every pending generation has: provider, model, options and headers.
macro_rules! pending_common {
    ($type:ty, $default:ident) => {
        impl $type {
            /// The provider, a [`Lab`](crate::Lab), or providers to fail over between, each with
            /// an optional model: `generate($provider)`. The `ai` config's default otherwise.
            #[must_use]
            pub fn provider(mut self, providers: impl Into<Providers>) -> Self {
                self.providers = providers.into();
                self
            }

            /// The model, the provider's default otherwise: `generate(model: ...)`.
            #[must_use]
            pub fn model(mut self, model: impl Into<String>) -> Self {
                let model = model.into();
                if self.providers.is_empty() {
                    self.providers = Providers::from(config::current().$default.clone());
                }
                for provider in &mut self.providers.0 {
                    provider.1 = Some(model.clone());
                }
                self
            }

            /// Options merged into the provider's request, as they are or per provider:
            /// `withProviderOptions()`.
            #[must_use]
            pub fn with_provider_options(mut self, options: impl Into<PerProvider>) -> Self {
                self.provider_options = options.into();
                self
            }

            /// Headers sent with the provider's request, as they are or per provider:
            /// `withHeaders()`.
            #[must_use]
            pub fn with_headers(mut self, headers: impl Into<PerProvider>) -> Self {
                self.headers = headers.into();
                self
            }
        }
    };
}

pending_common!(PendingImageGeneration, default_for_images);

impl PendingImageGeneration {
    /// Images to edit: `attachments()`.
    #[must_use]
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = File>) -> Self {
        self.attachments = attachments.into_iter().collect();
        self
    }

    /// The size, such as `1:1` or `1024x1024`: `size()`.
    #[must_use]
    pub fn size(mut self, size: impl Into<String>) -> Self {
        self.size = Some(size.into());
        self
    }

    /// `square()`.
    #[must_use]
    pub fn square(self) -> Self {
        self.size("1:1")
    }

    /// `portrait()`.
    #[must_use]
    pub fn portrait(self) -> Self {
        self.size("2:3")
    }

    /// `landscape()`.
    #[must_use]
    pub fn landscape(self) -> Self {
        self.size("3:2")
    }

    /// `low`, `medium` or `high`: `quality()`.
    #[must_use]
    pub fn quality(mut self, quality: impl Into<String>) -> Self {
        self.quality = Some(quality.into());
        self
    }

    /// The timeout in seconds, 120 by default: `timeout()`.
    #[must_use]
    pub fn timeout(mut self, seconds: Option<u64>) -> Self {
        self.timeout = seconds;
        self
    }

    /// Generates the image: `generate()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider can't generate images, or every provider failed.
    pub async fn generate(self) -> laravel::Result<ImageResponse> {
        let default = config::current().default_for_images.clone();
        with_failover(self.providers.clone(), default, |provider, model| {
            let pending = self.clone();
            async move {
                let options = pending.provider_options.resolve(&provider);
                let headers = headers_of(&pending.headers.resolve(&provider));
                let model = model.unwrap_or_else(|| provider.default_image_model());
                image(&provider, &model, pending, options, headers)
                    .await
                    .map_err(|error| (error, model))
            }
        })
        .await
    }

    /// Generates the image on the queue, once the returned [`QueuedResponse`] is awaited:
    /// `queue()`. Awaiting it fails for an attachment that isn't a local or stored image, or when
    /// the job can't be dispatched.
    pub fn queue(self) -> QueuedResponse<ImageResponse> {
        let queueable = |file: &File| {
            file.kind == FileKind::Image && matches!(file.source, FileSource::Local { .. } | FileSource::Stored { .. })
        };
        if !self.attachments.iter().all(queueable) {
            return QueuedResponse::failed(
                AiError::Unsupported(
                    "Only local images or images stored on a filesystem disk may be attachments for queued image generations."
                        .into(),
                )
                .into(),
            );
        }
        let prompt = QueuedImagePrompt {
            prompt: self.prompt,
            attachments: self.attachments,
            size: self.size,
            quality: self.quality,
            providers: (!self.providers.is_empty()).then_some(self.providers.0),
            timeout: self.timeout,
            provider_options: self.provider_options.queued(),
        };
        if Image::is_faked() {
            with_fakes(|fakes| fakes.images.queued.push(prompt.clone()));
        }
        let headers = self.headers.queued();
        QueuedResponse::dispatching(move |callbacks| async move {
            GenerateImage {
                prompt,
                headers,
                callbacks,
            }
            .dispatch()
            .await?;
            Ok(())
        })
    }
}

impl IntoFuture for PendingImageGeneration {
    type Output = laravel::Result<ImageResponse>;
    type IntoFuture = BoxFuture<Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.generate())
    }
}

/// `GeneratesImages::image()`: the provider's gateway, or the fake one, between the events.
async fn image(
    provider: &Provider,
    model: &str,
    pending: PendingImageGeneration,
    provider_options: Map<String, Value>,
    headers: Vec<(String, String)>,
) -> laravel::Result<ImageResponse> {
    let invocation_id = laravel::str::uuid7().to_string();
    let prompt = ImagePrompt {
        prompt: pending.prompt,
        attachments: pending.attachments,
        size: pending.size,
        quality: pending.quality,
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        timeout: pending.timeout,
        provider_options,
    };
    let faked = Image::is_faked();
    if faked {
        with_fakes(|fakes| fakes.images.generated.push(prompt.clone()));
    }
    events::dispatch(events::GeneratingImage {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        prompt: prompt.clone(),
    })
    .await?;
    let result = if faked {
        fake_image(provider, model, &prompt)
    } else {
        match provider.driver() {
            "openai" | "azure" | "xai" => crate::gateway::openai::generate_image(provider, &prompt, headers).await,
            "gemini" => crate::gateway::gemini::generate_image(provider, &prompt, headers).await,
            "bedrock" => crate::gateway::bedrock::generate_image(provider, &prompt, headers).await,
            "openrouter" => crate::gateway::openrouter::generate_image(provider, &prompt, headers).await,
            _ => Err(unsupported(provider, "image generation")),
        }
    };
    match result {
        Ok(response) => {
            events::dispatch(events::ImageGenerated {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                response: response.clone(),
            })
            .await?;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::ImageFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

fn fake_image(provider: &Provider, model: &str, prompt: &ImagePrompt) -> laravel::Result<ImageResponse> {
    let (response, prevent) = with_fakes(|fakes| match fakes.images.gateway.as_mut() {
        Some(gateway) => (gateway.next(prompt), gateway.prevent_stray),
        None => (None, false),
    });
    let content = match response {
        Some(FakeMediaResponse::Response(response)) => return Ok(response),
        Some(FakeMediaResponse::Content(content)) => content,
        Some(FakeMediaResponse::Using(_)) => unreachable!("closures are called by `next`"),
        None if prevent => {
            return Err(AiError::Unsupported("Attempted image generation without a fake response.".into()).into());
        }
        None => base64::engine::general_purpose::STANDARD.encode("fake-image-content"),
    };
    Ok(ImageResponse {
        images: vec![GeneratedImage::new(content, Some("image/png"))],
        usage: ImageUsage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

/// Generates a queued image: the `GenerateImage` job.
#[derive(Debug, Clone, Serialize, Deserialize, laravel::queue::Queueable)]
pub struct GenerateImage {
    callbacks: Callbacks,
    prompt: QueuedImagePrompt,
    headers: Map<String, Value>,
}

#[laravel::queue::job(name = "laravel-ai.generate-image")]
impl GenerateImage {
    async fn handle(self) -> laravel::Result<()> {
        let prompt = self.prompt;
        let mut pending = Image::of(prompt.prompt)?
            .attachments(prompt.attachments)
            .timeout(prompt.timeout)
            .with_provider_options(prompt.provider_options)
            .with_headers(self.headers);
        pending.size = prompt.size;
        pending.quality = prompt.quality;
        if let Some(providers) = prompt.providers {
            pending.providers = Providers(providers);
        }
        let response = pending.generate().await?;
        self.callbacks.then(&response).await
    }

    async fn failed(self, error: &laravel::Error) -> laravel::Result<()> {
        self.callbacks.catch(error).await
    }
}

// ---------------------------------------------------------------------------------------------
// Audio
// ---------------------------------------------------------------------------------------------

/// Generated speech, as base64: `AudioResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioResponse {
    /// The audio as base64.
    pub audio: String,
    /// The usage.
    pub usage: Usage,
    /// The provider and model.
    pub meta: Meta,
    /// The MIME type.
    pub mime: Option<String>,
    #[serde(skip)]
    storage_name: OnceLock<String>,
}

impl AudioResponse {
    /// Speech from base64 content.
    pub fn new(audio: impl Into<String>, usage: Usage, meta: Meta, mime: Option<&str>) -> Self {
        Self {
            audio: audio.into(),
            usage,
            meta,
            mime: mime.map(str::to_owned),
            storage_name: OnceLock::new(),
        }
    }

    /// The audio's bytes: `content()`.
    pub fn content(&self) -> Vec<u8> {
        decode(&self.audio)
    }

    /// The MIME type: `mimeType()`.
    pub fn mime_type(&self) -> Option<&str> {
        self.mime.as_deref()
    }

    fn random_storage_name(&self) -> String {
        self.storage_name
            .get_or_init(|| {
                let extension = match self.mime.as_deref() {
                    Some("audio/wav" | "audio/x-wav") => ".wav",
                    Some("audio/opus") => ".opus",
                    Some("audio/pcm") => ".pcm",
                    Some("audio/ulaw") => ".ulaw",
                    Some("audio/alaw") => ".alaw",
                    _ => ".mp3",
                };
                format!("{}{extension}", laravel::str::random(40))
            })
            .clone()
    }
}

storable!(AudioResponse);

/// A speech generation, as listeners and fakes see it: `AudioPrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioPrompt {
    /// The text to speak.
    pub text: String,
    /// The voice.
    pub voice: String,
    /// How to speak.
    pub instructions: Option<String>,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The provider options.
    pub provider_options: Map<String, Value>,
}

/// A queued speech generation: `QueuedAudioPrompt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedAudioPrompt {
    /// The text to speak.
    pub text: String,
    /// The voice.
    pub voice: String,
    /// How to speak.
    pub instructions: Option<String>,
    /// The providers and models, when given.
    pub providers: Option<Vec<(String, Option<String>)>>,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The provider options given as they are.
    pub provider_options: Map<String, Value>,
}

macro_rules! audio_prompt_helpers {
    ($type:ty) => {
        impl $type {
            /// Whether the text contains `text`: `contains()`.
            pub fn contains(&self, text: &str) -> bool {
                self.text.contains(text)
            }

            /// `isMale()`.
            pub fn is_male(&self) -> bool {
                self.voice == "default-male"
            }

            /// `isFemale()`.
            pub fn is_female(&self) -> bool {
                self.voice == "default-female"
            }
        }
    };
}

audio_prompt_helpers!(AudioPrompt);
audio_prompt_helpers!(QueuedAudioPrompt);

/// Speech generation: `Laravel\Ai\Audio`.
#[derive(Debug, Clone, Copy)]
pub struct Audio;

impl Audio {
    /// Speech of a text: `Audio::of()`.
    ///
    /// # Errors
    ///
    /// Fails for a blank text: "Text content is required to generate audio."
    pub fn of(text: impl Into<String>) -> laravel::Result<PendingAudioGeneration> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(AiError::InvalidArgument("Text content is required to generate audio.".into()).into());
        }
        Ok(PendingAudioGeneration {
            text,
            voice: "default-female".into(),
            instructions: None,
            timeout: 30,
            providers: Providers::default(),
            provider_options: PerProvider::None,
            headers: PerProvider::None,
        })
    }
}

assertions!(
    Audio,
    audio,
    AudioPrompt,
    QueuedAudioPrompt,
    AudioResponse,
    AudioFake,
    "audio"
);

/// A speech generation: `PendingAudioGeneration`.
#[derive(Debug, Clone)]
pub struct PendingAudioGeneration {
    text: String,
    voice: String,
    instructions: Option<String>,
    timeout: u64,
    providers: Providers,
    provider_options: PerProvider,
    headers: PerProvider,
}

pending_common!(PendingAudioGeneration, default_for_audio);

impl PendingAudioGeneration {
    /// The voice, such as a provider's voice ID: `voice()`.
    #[must_use]
    pub fn voice(mut self, voice: impl Into<String>) -> Self {
        self.voice = voice.into();
        self
    }

    /// `male()`.
    #[must_use]
    pub fn male(self) -> Self {
        self.voice("default-male")
    }

    /// `female()`.
    #[must_use]
    pub fn female(self) -> Self {
        self.voice("default-female")
    }

    /// How to speak: `instructions()`.
    #[must_use]
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// The timeout in seconds, 30 by default: `timeout()`.
    #[must_use]
    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }

    /// Generates the speech: `generate()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider can't generate audio, or every provider failed.
    pub async fn generate(self) -> laravel::Result<AudioResponse> {
        let default = config::current().default_for_audio.clone();
        with_failover(self.providers.clone(), default, |provider, model| {
            let pending = self.clone();
            async move {
                let options = pending.provider_options.resolve(&provider);
                let headers = headers_of(&pending.headers.resolve(&provider));
                let model = model.unwrap_or_else(|| provider.default_audio_model());
                audio(&provider, &model, pending, options, headers)
                    .await
                    .map_err(|error| (error, model))
            }
        })
        .await
    }

    /// Generates the speech on the queue, once the returned [`QueuedResponse`] is awaited:
    /// `queue()`.
    pub fn queue(self) -> QueuedResponse<AudioResponse> {
        let prompt = QueuedAudioPrompt {
            text: self.text,
            voice: self.voice,
            instructions: self.instructions,
            providers: (!self.providers.is_empty()).then_some(self.providers.0),
            timeout: self.timeout,
            provider_options: self.provider_options.queued(),
        };
        if Audio::is_faked() {
            with_fakes(|fakes| fakes.audio.queued.push(prompt.clone()));
        }
        let headers = self.headers.queued();
        QueuedResponse::dispatching(move |callbacks| async move {
            GenerateAudio {
                prompt,
                headers,
                callbacks,
            }
            .dispatch()
            .await?;
            Ok(())
        })
    }
}

impl IntoFuture for PendingAudioGeneration {
    type Output = laravel::Result<AudioResponse>;
    type IntoFuture = BoxFuture<Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.generate())
    }
}

/// `GeneratesAudio::audio()`.
async fn audio(
    provider: &Provider,
    model: &str,
    pending: PendingAudioGeneration,
    provider_options: Map<String, Value>,
    headers: Vec<(String, String)>,
) -> laravel::Result<AudioResponse> {
    let invocation_id = laravel::str::uuid7().to_string();
    let prompt = AudioPrompt {
        text: pending.text,
        voice: pending.voice,
        instructions: pending.instructions,
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        timeout: pending.timeout,
        provider_options,
    };
    let faked = Audio::is_faked();
    if faked {
        with_fakes(|fakes| fakes.audio.generated.push(prompt.clone()));
    }
    events::dispatch(events::GeneratingAudio {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        prompt: prompt.clone(),
    })
    .await?;
    let result = if faked {
        fake_audio(provider, model, &prompt)
    } else {
        match provider.driver() {
            "openai" => crate::gateway::openai::generate_audio(provider, &prompt, headers).await,
            "gemini" => crate::gateway::gemini::generate_audio(provider, &prompt, headers).await,
            "mistral" => crate::gateway::mistral::generate_audio(provider, &prompt, headers).await,
            "openrouter" => crate::gateway::openrouter::generate_audio(provider, &prompt, headers).await,
            "eleven" => crate::gateway::elevenlabs::generate_audio(provider, &prompt, headers).await,
            _ => Err(unsupported(provider, "audio generation")),
        }
    };
    match result {
        Ok(response) => {
            events::dispatch(events::AudioGenerated {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                response: response.clone(),
            })
            .await?;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::AudioFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

fn fake_audio(provider: &Provider, model: &str, prompt: &AudioPrompt) -> laravel::Result<AudioResponse> {
    let (response, prevent) = with_fakes(|fakes| match fakes.audio.gateway.as_mut() {
        Some(gateway) => (gateway.next(prompt), gateway.prevent_stray),
        None => (None, false),
    });
    let content = match response {
        Some(FakeMediaResponse::Response(response)) => return Ok(response),
        Some(FakeMediaResponse::Content(content)) => content,
        Some(FakeMediaResponse::Using(_)) => unreachable!("closures are called by `next`"),
        None if prevent => {
            return Err(AiError::Unsupported("Attempted audio generation without a fake response.".into()).into());
        }
        None => base64::engine::general_purpose::STANDARD.encode("fake-audio-content"),
    };
    Ok(AudioResponse::new(
        content,
        Usage::default(),
        Meta::new(provider.name(), model),
        None,
    ))
}

/// Generates queued speech: the `GenerateAudio` job.
#[derive(Debug, Clone, Serialize, Deserialize, laravel::queue::Queueable)]
pub struct GenerateAudio {
    callbacks: Callbacks,
    prompt: QueuedAudioPrompt,
    headers: Map<String, Value>,
}

#[laravel::queue::job(name = "laravel-ai.generate-audio")]
impl GenerateAudio {
    async fn handle(self) -> laravel::Result<()> {
        let prompt = self.prompt;
        let mut pending = Audio::of(prompt.text)?
            .voice(prompt.voice)
            .timeout(prompt.timeout)
            .with_provider_options(prompt.provider_options)
            .with_headers(self.headers);
        pending.instructions = prompt.instructions;
        if let Some(providers) = prompt.providers {
            pending.providers = Providers(providers);
        }
        let response = pending.generate().await?;
        self.callbacks.then(&response).await
    }

    async fn failed(self, error: &laravel::Error) -> laravel::Result<()> {
        self.callbacks.catch(error).await
    }
}

// ---------------------------------------------------------------------------------------------
// Transcription
// ---------------------------------------------------------------------------------------------

/// A part of a transcription: `TranscriptionSegment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionSegment {
    /// The text.
    pub text: String,
    /// The speaker, for a diarized transcription.
    pub speaker: String,
    /// The start, in seconds.
    pub start_seconds: f64,
    /// The end, in seconds.
    pub end_seconds: f64,
}

/// Usage of a transcription: `TranscriptionUsage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionUsage {
    /// The tokens, as of text.
    #[serde(flatten)]
    pub text: TextUsage,
    /// The audio's length in seconds.
    pub audio_seconds: Option<f64>,
}

impl TranscriptionUsage {
    /// `TranscriptionUsage::from()`.
    pub const fn from(text: TextUsage, audio_seconds: Option<f64>) -> Self {
        Self { text, audio_seconds }
    }
}

/// A transcription: `TranscriptionResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionResponse {
    /// The text.
    pub text: String,
    /// The segments.
    pub segments: Vec<TranscriptionSegment>,
    /// The usage.
    pub usage: TranscriptionUsage,
    /// The provider and model.
    pub meta: Meta,
}

impl std::fmt::Display for TranscriptionResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.text)
    }
}

/// A transcription, as listeners and fakes see it: `TranscriptionPrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionPrompt {
    /// The audio.
    pub audio: File,
    /// The language.
    pub language: Option<String>,
    /// Whether the text is split by speaker.
    pub diarize: bool,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: Option<u64>,
    /// The provider options.
    pub provider_options: Map<String, Value>,
}

impl TranscriptionPrompt {
    /// `isDiarized()`.
    pub fn is_diarized(&self) -> bool {
        self.diarize
    }
}

/// A queued transcription: `QueuedTranscriptionPrompt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedTranscriptionPrompt {
    /// The audio.
    pub audio: File,
    /// The language.
    pub language: Option<String>,
    /// Whether the text is split by speaker.
    pub diarize: bool,
    /// The providers and models, when given.
    pub providers: Option<Vec<(String, Option<String>)>>,
    /// The timeout in seconds.
    pub timeout: Option<u64>,
    /// The provider options given as they are.
    pub provider_options: Map<String, Value>,
}

impl QueuedTranscriptionPrompt {
    /// `isDiarized()`.
    pub fn is_diarized(&self) -> bool {
        self.diarize
    }
}

/// Speech to text: `Laravel\Ai\Transcription`.
#[derive(Debug, Clone, Copy)]
pub struct Transcription;

impl Transcription {
    /// A transcription of an audio file: `Transcription::of()`.
    pub fn of(audio: File) -> PendingTranscriptionGeneration {
        PendingTranscriptionGeneration {
            audio,
            language: None,
            diarize: false,
            timeout: 30,
            providers: Providers::default(),
            provider_options: PerProvider::None,
            headers: PerProvider::None,
        }
    }

    /// Base64 audio: `Transcription::fromBase64()`, and `of()` with a string.
    pub fn from_base64(base64: impl Into<String>, mime: Option<&str>) -> PendingTranscriptionGeneration {
        Self::of(crate::files::Audio::from_base64(base64, mime))
    }

    /// A local file: `Transcription::fromPath()`.
    pub fn from_path(path: impl Into<String>, mime: Option<&str>) -> PendingTranscriptionGeneration {
        let mut audio = crate::files::Audio::from_path(path);
        audio.mime = mime.map(str::to_owned);
        Self::of(audio)
    }

    /// A file on a disk, the default one without `disk`: `Transcription::fromStorage()`.
    pub fn from_storage(path: impl Into<String>, disk: Option<&str>) -> PendingTranscriptionGeneration {
        Self::of(crate::files::Audio::from_storage(path, disk))
    }

    /// An uploaded file: `Transcription::fromUpload()`.
    ///
    /// # Errors
    ///
    /// Fails when the upload can't be read.
    pub async fn from_upload(file: &laravel::http::UploadedFile) -> laravel::Result<PendingTranscriptionGeneration> {
        let bytes = file.bytes().await?;
        Ok(Self::of(crate::files::Audio::from_bytes(
            &bytes,
            file.client_content_type(),
        )))
    }
}

assertions!(
    Transcription,
    transcriptions,
    TranscriptionPrompt,
    QueuedTranscriptionPrompt,
    TranscriptionResponse,
    TranscriptionFake,
    "transcription"
);

/// A transcription: `PendingTranscriptionGeneration`.
#[derive(Debug, Clone)]
pub struct PendingTranscriptionGeneration {
    audio: File,
    language: Option<String>,
    diarize: bool,
    timeout: u64,
    providers: Providers,
    provider_options: PerProvider,
    headers: PerProvider,
}

pending_common!(PendingTranscriptionGeneration, default_for_transcription);

impl PendingTranscriptionGeneration {
    /// The audio's language: `language()`.
    #[must_use]
    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Splits the text by speaker: `diarize()`.
    #[must_use]
    pub fn diarize(mut self, diarize: bool) -> Self {
        self.diarize = diarize;
        self
    }

    /// The timeout in seconds, 30 by default: `timeout()`.
    #[must_use]
    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }

    /// Transcribes the audio: `generate()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider can't transcribe, an option isn't supported, or every provider
    /// failed.
    pub async fn generate(self) -> laravel::Result<TranscriptionResponse> {
        let default = config::current().default_for_transcription.clone();
        with_failover(self.providers.clone(), default, |provider, model| {
            let pending = self.clone();
            async move {
                let model = model.unwrap_or_else(|| provider.default_transcription_model());
                let model = provider
                    .required_model("transcription", model)
                    .map_err(|error| (error, String::new()))?;
                let options = pending.provider_options.resolve(&provider);
                let headers = headers_of(&pending.headers.resolve(&provider));
                transcribe(&provider, &model, pending, options, headers)
                    .await
                    .map_err(|error| (error, model))
            }
        })
        .await
    }

    /// Transcribes the audio on the queue, once the returned [`QueuedResponse`] is awaited:
    /// `queue()`. Awaiting it fails for audio that isn't a local or stored file, or when the job
    /// can't be dispatched.
    pub fn queue(self) -> QueuedResponse<TranscriptionResponse> {
        if !matches!(self.audio.source, FileSource::Local { .. } | FileSource::Stored { .. }) {
            return QueuedResponse::failed(
                AiError::Unsupported(
                    "Only local audio or audio stored on a filesystem disk may be attachments for queued transcription generations."
                        .into(),
                )
                .into(),
            );
        }
        let prompt = QueuedTranscriptionPrompt {
            audio: self.audio,
            language: self.language,
            diarize: self.diarize,
            providers: (!self.providers.is_empty()).then_some(self.providers.0),
            timeout: Some(self.timeout),
            provider_options: self.provider_options.queued(),
        };
        if Transcription::is_faked() {
            with_fakes(|fakes| fakes.transcriptions.queued.push(prompt.clone()));
        }
        let headers = self.headers.queued();
        QueuedResponse::dispatching(move |callbacks| async move {
            GenerateTranscription {
                prompt,
                headers,
                callbacks,
            }
            .dispatch()
            .await?;
            Ok(())
        })
    }
}

impl IntoFuture for PendingTranscriptionGeneration {
    type Output = laravel::Result<TranscriptionResponse>;
    type IntoFuture = BoxFuture<Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.generate())
    }
}

/// `GeneratesTranscriptions::transcribe()`.
async fn transcribe(
    provider: &Provider,
    model: &str,
    pending: PendingTranscriptionGeneration,
    provider_options: Map<String, Value>,
    headers: Vec<(String, String)>,
) -> laravel::Result<TranscriptionResponse> {
    let invocation_id = laravel::str::uuid7().to_string();
    let prompt = TranscriptionPrompt {
        audio: pending.audio,
        language: pending.language,
        diarize: pending.diarize,
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        timeout: Some(pending.timeout),
        provider_options,
    };
    let faked = Transcription::is_faked();
    if faked {
        with_fakes(|fakes| fakes.transcriptions.generated.push(prompt.clone()));
    }
    events::dispatch(events::GeneratingTranscription {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        prompt: prompt.clone(),
    })
    .await?;
    let result = if faked {
        fake_transcription(provider, model, &prompt)
    } else {
        match provider.driver() {
            "openai" => crate::gateway::openai::generate_transcription(provider, &prompt, headers).await,
            "gemini" => crate::gateway::gemini::generate_transcription(provider, &prompt, headers).await,
            "groq" => crate::gateway::groq::generate_transcription(provider, &prompt, headers).await,
            "mistral" => crate::gateway::mistral::generate_transcription(provider, &prompt, headers).await,
            "openrouter" => crate::gateway::openrouter::generate_transcription(provider, &prompt, headers).await,
            "eleven" => crate::gateway::elevenlabs::generate_transcription(provider, &prompt, headers).await,
            "openai-compatible" => {
                crate::gateway::chat::generate_transcription(
                    provider,
                    &crate::gateway::chat::OPENAI_COMPATIBLE,
                    &prompt,
                    headers,
                )
                .await
            }
            _ => Err(unsupported(provider, "transcription")),
        }
    };
    match result {
        Ok(response) => {
            events::dispatch(events::TranscriptionGenerated {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                response: response.clone(),
            })
            .await?;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::TranscriptionFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

fn fake_transcription(
    provider: &Provider,
    model: &str,
    prompt: &TranscriptionPrompt,
) -> laravel::Result<TranscriptionResponse> {
    let (response, prevent) = with_fakes(|fakes| match fakes.transcriptions.gateway.as_mut() {
        Some(gateway) => (gateway.next(prompt), gateway.prevent_stray),
        None => (None, false),
    });
    let text = match response {
        Some(FakeMediaResponse::Response(response)) => return Ok(response),
        Some(FakeMediaResponse::Content(text)) => text,
        Some(FakeMediaResponse::Using(_)) => unreachable!("closures are called by `next`"),
        None if prevent => {
            return Err(
                AiError::Unsupported("Attempted transcription generation without a fake response.".into()).into(),
            );
        }
        None => "Fake transcription text.".to_owned(),
    };
    Ok(TranscriptionResponse {
        segments: vec![TranscriptionSegment {
            text: text.clone(),
            speaker: "Speaker 1".to_owned(),
            start_seconds: 0.0,
            end_seconds: 1.0,
        }],
        text,
        usage: TranscriptionUsage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

/// Transcribes queued audio: the `GenerateTranscription` job.
#[derive(Debug, Clone, Serialize, Deserialize, laravel::queue::Queueable)]
pub struct GenerateTranscription {
    callbacks: Callbacks,
    prompt: QueuedTranscriptionPrompt,
    headers: Map<String, Value>,
}

#[laravel::queue::job(name = "laravel-ai.generate-transcription")]
impl GenerateTranscription {
    async fn handle(self) -> laravel::Result<()> {
        let prompt = self.prompt;
        let mut pending = Transcription::of(prompt.audio)
            .diarize(prompt.diarize)
            .with_provider_options(prompt.provider_options)
            .with_headers(self.headers);
        pending.language = prompt.language;
        if let Some(timeout) = prompt.timeout {
            pending.timeout = timeout;
        }
        if let Some(providers) = prompt.providers {
            pending.providers = Providers(providers);
        }
        let response = pending.generate().await?;
        self.callbacks.then(&response).await
    }

    async fn failed(self, error: &laravel::Error) -> laravel::Result<()> {
        self.callbacks.catch(error).await
    }
}

/// The audio's file name for an upload: `ResolvesAudioFilenames::audioFilename()`.
pub(crate) fn audio_filename(audio: &File, mime: Option<&str>) -> String {
    if let Some(name) = audio.name.as_deref().filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    let extension = match mime {
        Some("audio/webm") => "webm",
        Some("audio/ogg" | "audio/ogg; codecs=opus") => "ogg",
        Some("audio/wav" | "audio/x-wav") => "wav",
        Some("audio/mp4" | "audio/m4a" | "audio/x-m4a") => "m4a",
        Some("audio/flac" | "audio/x-flac") => "flac",
        Some("audio/mpga") => "mpga",
        _ => "mp3",
    };
    format!("audio.{extension}")
}

/// `WrapsPcmAudio::pcmToWav()`: 16-bit PCM in a WAV container.
pub(crate) fn pcm_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let data_size = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;
    let mut wav = Vec::with_capacity(pcm.len() + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_size).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}
