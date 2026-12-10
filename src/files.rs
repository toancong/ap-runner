//! Attachments: `Laravel\Ai\Files` (`Image`, `Document`, `Audio`, `Video`), from base64, a local
//! path, a storage disk, a URL, or a file the provider stores.

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    /// An image.
    Image,
    /// A document, such as a PDF.
    Document,
    /// Audio.
    Audio,
    /// Video.
    Video,
}

/// Where a file's content is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "kebab-case")]
pub enum FileSource {
    /// Base64 content: `fromBase64()`.
    Base64 {
        /// The base64 data.
        data: String,
    },
    /// A local file: `fromPath()`.
    Local {
        /// The path.
        path: String,
    },
    /// A file on a storage disk: `fromStorage()`.
    Stored {
        /// The path on the disk.
        path: String,
        /// The disk, or the default one.
        disk: Option<String>,
    },
    /// A URL: `fromUrl()`.
    Remote {
        /// The URL.
        url: String,
    },
    /// A file the provider stores: `fromId()`.
    Provider {
        /// The provider's file ID.
        id: String,
    },
}

/// An attachment: PHP's `File` classes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct File {
    /// What it is.
    pub kind: FileKind,
    /// Where its content is.
    pub source: FileSource,
    /// The MIME type, when known.
    pub mime: Option<String>,
    /// The name: `as()`.
    pub name: Option<String>,
    /// Options merged into the provider's part: `withProviderOptions()`.
    #[serde(default)]
    pub provider_options: Map<String, Value>,
    /// Headers sent when the file is uploaded to a provider: `withHeaders()`.
    #[serde(default)]
    pub headers: Map<String, Value>,
}

macro_rules! constructors {
    ($(#[$doc:meta])* $name:ident, $kind:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy)]
        pub struct $name;

        impl $name {
            /// From base64 content: `fromBase64()`.
            pub fn from_base64(data: impl Into<String>, mime: Option<&str>) -> File {
                File::new($kind, FileSource::Base64 { data: data.into() }, mime)
            }

            /// From raw content.
            pub fn from_bytes(bytes: &[u8], mime: Option<&str>) -> File {
                Self::from_base64(base64::engine::general_purpose::STANDARD.encode(bytes), mime)
            }

            /// From a local file: `fromPath()`.
            pub fn from_path(path: impl Into<String>) -> File {
                File::new($kind, FileSource::Local { path: path.into() }, None)
            }

            /// From a file on a storage disk, the default one without `disk`: `fromStorage()`.
            pub fn from_storage(path: impl Into<String>, disk: Option<&str>) -> File {
                File::new($kind, FileSource::Stored { path: path.into(), disk: disk.map(str::to_owned) }, None)
            }

            /// From a URL: `fromUrl()`.
            pub fn from_url(url: impl Into<String>) -> File {
                File::new($kind, FileSource::Remote { url: url.into() }, None)
            }
        }
    };
}

constructors!(
    /// Images: `Laravel\Ai\Files\Image`.
    Image,
    FileKind::Image
);
constructors!(
    /// Documents: `Laravel\Ai\Files\Document`.
    Document,
    FileKind::Document
);
constructors!(
    /// Audio: `Laravel\Ai\Files\Audio`.
    Audio,
    FileKind::Audio
);
constructors!(
    /// Video: `Laravel\Ai\Files\Video`.
    Video,
    FileKind::Video
);

impl Image {
    /// A file the provider stores: `Image::fromId()`.
    pub fn from_id(id: impl Into<String>) -> File {
        File::new(FileKind::Image, FileSource::Provider { id: id.into() }, None)
    }
}

impl Document {
    /// A file the provider stores: `Document::fromId()`.
    pub fn from_id(id: impl Into<String>) -> File {
        File::new(FileKind::Document, FileSource::Provider { id: id.into() }, None)
    }

    /// Text content: `Document::fromString()`.
    pub fn from_string(content: &str, mime: Option<&str>) -> File {
        Self::from_bytes(content.as_bytes(), Some(mime.unwrap_or("text/plain")))
    }
}

impl File {
    fn new(kind: FileKind, source: FileSource, mime: Option<&str>) -> Self {
        Self {
            kind,
            source,
            mime: mime.map(str::to_owned),
            name: None,
            provider_options: Map::new(),
            headers: Map::new(),
        }
    }

    /// Headers sent when the file is uploaded to a provider: `withHeaders()`.
    #[must_use]
    pub fn with_headers(mut self, headers: Map<String, Value>) -> Self {
        self.headers = headers;
        self
    }

    /// The file's name: the given one, or the last part of its path or URL: `name()`.
    pub fn file_name(&self) -> Option<String> {
        if let Some(name) = &self.name {
            return Some(name.clone());
        }
        let path = match &self.source {
            FileSource::Local { path } | FileSource::Stored { path, .. } => path.as_str(),
            FileSource::Remote { url } => url
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .splitn(4, '/')
                .nth(3)
                .unwrap_or_default(),
            _ => return None,
        };
        Some(path.rsplit('/').next().unwrap_or_default().to_owned())
    }

    /// Uploads the file to a provider: `put()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider can't store files or the upload fails.
    pub async fn put(
        &self,
        mime: Option<&str>,
        name: Option<&str>,
        provider: Option<&str>,
    ) -> laravel::Result<crate::stored_files::StoredFileResponse> {
        let mime = mime.map(str::to_owned).or_else(|| self.mime.clone());
        let name = name.map(str::to_owned).or_else(|| self.file_name());
        crate::stored_files::Files::put(self.clone(), mime.as_deref(), name.as_deref(), provider).await
    }

    /// The provider's record of a provider file: `get()`.
    ///
    /// # Errors
    ///
    /// Fails for a file that isn't a provider file, or when the request fails.
    pub async fn get(&self, provider: Option<&str>) -> laravel::Result<crate::stored_files::FileResponse> {
        crate::stored_files::Files::get(self.provider_id()?, provider).await
    }

    /// Deletes a provider file: `delete()`.
    ///
    /// # Errors
    ///
    /// Fails for a file that isn't a provider file, or when the request fails.
    pub async fn delete(&self, provider: Option<&str>) -> laravel::Result<()> {
        crate::stored_files::Files::delete(self.provider_id()?, provider).await
    }

    fn provider_id(&self) -> laravel::Result<&str> {
        match &self.source {
            FileSource::Provider { id } => Ok(id),
            _ => Err(
                crate::error::AiError::Unsupported("Only provider files can be retrieved or deleted.".into()).into(),
            ),
        }
    }

    /// The name, such as a document's title: `as()`.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The MIME type.
    #[must_use]
    pub fn mime(mut self, mime: impl Into<String>) -> Self {
        self.mime = Some(mime.into());
        self
    }

    /// Options merged into the provider's part: `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        self.provider_options = options;
        self
    }

    /// The file's content.
    ///
    /// # Errors
    ///
    /// Fails when the file can't be read, downloaded or decoded, or for a provider file.
    pub async fn content(&self) -> laravel::Result<Vec<u8>> {
        Ok(match &self.source {
            FileSource::Base64 { data } => base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .map_err(|error| crate::error::AiError::InvalidArgument(error.to_string()))?,
            FileSource::Local { path } => std::fs::read(path)?,
            FileSource::Stored { path, disk } => {
                let disk = match disk {
                    Some(disk) => laravel::storage::disk(disk)?,
                    None => laravel::storage::default_disk()?,
                };
                disk.get(path).await?.to_vec()
            }
            FileSource::Remote { url } => crate::untrusted_url::fetch(url).await?.body,
            FileSource::Provider { .. } => {
                return Err(crate::error::AiError::Unsupported("A provider file has no local content.".into()).into());
            }
        })
    }

    /// The MIME type: the given one, or from the name's extension, or from the content.
    pub fn mime_type(&self, content: Option<&[u8]>) -> Option<String> {
        if let Some(mime) = &self.mime {
            return Some(mime.clone());
        }
        let name = match &self.source {
            FileSource::Local { path } | FileSource::Stored { path, .. } => Some(path.as_str()),
            FileSource::Remote { url } => Some(url.split(['?', '#']).next().unwrap_or(url)),
            _ => None,
        };
        name.and_then(mime_from_extension)
            .or_else(|| content.and_then(mime_from_content))
            .map(str::to_owned)
    }

    /// The file with its content inlined as base64, for a provider that needs the bytes. Remote
    /// files are inlined only when `remote` asks for it, and provider files stay as they are.
    pub(crate) async fn inlined(&self, remote: bool) -> laravel::Result<Self> {
        let inline = match &self.source {
            FileSource::Local { .. } | FileSource::Stored { .. } => true,
            FileSource::Remote { .. } => remote,
            _ => false,
        };
        if !inline {
            return Ok(self.clone());
        }
        let (content, mime) = match &self.source {
            // `HasRemoteContent::mimeType()`: the given type, or the response's `Content-Type`.
            FileSource::Remote { url } => {
                let fetched = crate::untrusted_url::fetch(url).await?;
                let declared = fetched
                    .content_type
                    .as_deref()
                    .and_then(|content_type| content_type.split(';').next())
                    .map(str::trim)
                    .filter(|content_type| !content_type.is_empty())
                    .map(str::to_owned);
                let mime = self.mime.clone().or(declared);
                (fetched.body, mime)
            }
            _ => {
                let content = self.content().await?;
                let mime = self.mime_type(Some(&content));
                (content, mime)
            }
        };
        Ok(Self {
            kind: self.kind,
            source: FileSource::Base64 {
                data: base64::engine::general_purpose::STANDARD.encode(&content),
            },
            mime,
            name: self.name.clone(),
            provider_options: self.provider_options.clone(),
            headers: self.headers.clone(),
        })
    }

    /// The base64 data of an inlined file.
    pub(crate) fn base64(&self) -> Option<&str> {
        match &self.source {
            FileSource::Base64 { data } => Some(data),
            _ => None,
        }
    }
}

fn mime_from_extension(name: &str) -> Option<&'static str> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => return None,
    })
}

fn mime_from_content(content: &[u8]) -> Option<&'static str> {
    Some(match content {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        [b'%', b'P', b'D', b'F', b'-', ..] => "application/pdf",
        [b'I', b'D', b'3', ..] => "audio/mpeg",
        _ => return None,
    })
}

/// The extension of a MIME type, for a document's fallback name: `fallbackFilename()`.
pub(crate) fn fallback_filename(mime: Option<&str>) -> String {
    let extension = match mime.unwrap_or_default() {
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "text/html" => "html",
        "application/json" => "json",
        _ => return "document".to_owned(),
    };
    format!("document.{extension}")
}

impl File {
    /// The file as PHP's `toArray()` stores it, such as `{"type": "local-image", "path": ...}`.
    pub fn to_array(&self) -> Value {
        let kind = match self.kind {
            FileKind::Image => "image",
            FileKind::Document => "document",
            FileKind::Audio => "audio",
            FileKind::Video => "video",
        };
        let mut array = Map::new();
        let source = match &self.source {
            FileSource::Base64 { data } => {
                array.insert("base64".into(), Value::String(data.clone()));
                "base64"
            }
            FileSource::Local { path } => {
                array.insert("path".into(), Value::String(path.clone()));
                "local"
            }
            FileSource::Stored { path, disk } => {
                array.insert("path".into(), Value::String(path.clone()));
                let disk = disk
                    .clone()
                    .unwrap_or_else(|| laravel::config().filesystems.default.clone());
                array.insert("disk".into(), Value::String(disk));
                "stored"
            }
            FileSource::Remote { url } => {
                array.insert("url".into(), Value::String(url.clone()));
                "remote"
            }
            FileSource::Provider { id } => {
                array.insert("id".into(), Value::String(id.clone()));
                "provider"
            }
        };
        array.insert("type".into(), Value::String(format!("{source}-{kind}")));
        array.insert("name".into(), self.name.clone().map_or(Value::Null, Value::String));
        if !matches!(self.source, FileSource::Provider { .. } | FileSource::Stored { .. }) {
            array.insert("mime".into(), self.mime.clone().map_or(Value::Null, Value::String));
        }
        Value::Object(array)
    }

    /// A file from PHP's stored array: `File::fromArray()`.
    pub fn from_array(data: &Value) -> Option<Self> {
        let (source, kind) = data["type"].as_str()?.split_once('-')?;
        let kind = match kind {
            "image" => FileKind::Image,
            "document" => FileKind::Document,
            "audio" => FileKind::Audio,
            "video" => FileKind::Video,
            _ => return None,
        };
        let text = |key: &str| data[key].as_str().map(str::to_owned);
        let source = match source {
            "base64" => FileSource::Base64 { data: text("base64")? },
            "local" => FileSource::Local { path: text("path")? },
            "stored" => FileSource::Stored {
                path: text("path")?,
                disk: text("disk"),
            },
            "remote" | "s3" => FileSource::Remote { url: text("url")? },
            "provider" => FileSource::Provider { id: text("id")? },
            _ => return None,
        };
        Some(Self {
            kind,
            source,
            mime: text("mime"),
            name: text("name"),
            provider_options: Map::new(),
            headers: Map::new(),
        })
    }
}
