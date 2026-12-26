//! Files are staged privately; the controller owns storage and promotion.
//! Only fixed endpoints on the authenticated controller origin are used.
use anyhow::{Context, Result, ensure};
use ring::digest::{Context as Digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{ffi::CString, fs::{File, OpenOptions}, io::SeekFrom, os::fd::{AsRawFd, FromRawFd}, os::unix::fs::{MetadataExt, OpenOptionsExt}, path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use url::Url;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub content_type: Option<String>,
}

pub(crate) fn path_ok(path: &str) -> bool {
    !path.is_empty() && path.len() <= 1024
        && !path.bytes().any(|b| b.is_ascii_control() || b"\\:".contains(&b))
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

pub(crate) fn type_ok(value: &str) -> bool {
    let Some((major, minor)) = value.split_once('/') else { return false; };
    value.len() <= 128 && [major, minor].iter().all(|v| !v.is_empty()
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b)))
}

fn hex_digest(digest: ring::digest::Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn open_declared(root: &Path, path: &str) -> Result<File> {
    ensure!(path_ok(path), "invalid logical artifact path");
    let mut root = OpenOptions::new().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(root)?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let part = CString::new(part)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK
            | if parts.peek().is_some() { libc::O_DIRECTORY } else { 0 };
        // SAFETY: the parent fd stays open during openat; the path is one
        // validated NUL-terminated component, never an absolute path.
        let raw = unsafe { libc::openat(root.as_raw_fd(), part.as_ptr(), flags) };
        if raw < 0 { return Err(std::io::Error::last_os_error().into()); }
        // SAFETY: successful openat returns a uniquely owned descriptor.
        root = unsafe { File::from_raw_fd(raw) };
    }
    Ok(root)
}

/// Open each component without following symlinks; never reopen by path after
/// inspecting the output. The caller runs this after the managed job stops.
pub(crate) async fn collect(root: &Path, path: &str, limit: u64) -> Result<(Manifest, File)> {
    let file = open_declared(root, path)?;
    let meta = file.metadata()?;
    let mut file = tokio::fs::File::from_std(file);
    ensure!(meta.is_file() && meta.nlink() == 1 && meta.len() <= limit, "invalid artifact file");
    let mut ctx = Digest::new(&SHA256);
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).await?;
        if n == 0 { break; }
        bytes = bytes.checked_add(n as u64).context("artifact size overflow")?;
        ensure!(bytes <= limit, "artifact exceeds byte limit");
        ctx.update(&buffer[..n]);
    }
    ensure!(bytes == meta.len() && file.metadata().await?.len() == bytes, "artifact changed during collection");
    file.seek(SeekFrom::Start(0)).await?;
    Ok((Manifest { path:path.to_owned(), sha256:hex_digest(ctx.finish()), bytes,
        content_type:Some("application/octet-stream".into()) }, file.into_std().await))
}

#[derive(Debug)]
struct TransferRejected(u16);
impl std::fmt::Display for TransferRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "artifact transfer rejected (HTTP {})", self.0) }
}
impl std::error::Error for TransferRejected {}

pub(crate) fn rejected_status(error:&anyhow::Error)->Option<u16> {
    error.downcast_ref::<TransferRejected>().map(|e|e.0)
}

pub(crate) struct Limits { pub bytes: u64, pub timeout: Duration }
impl Limits {
    pub(crate) fn from_env() -> Result<Self> {
        fn get(name: &str, default: u64, max: u64) -> Result<u64> {
            let value = match std::env::var(name) {
                Ok(v) => v.parse::<u64>().context("invalid artifact transfer limit")?,
                Err(std::env::VarError::NotPresent) => default,
                Err(e) => return Err(e.into()),
            };
            ensure!((1..=max).contains(&value), "artifact transfer limit outside range");
            Ok(value)
        }
        Ok(Self { bytes:get("RUNNER_ARTIFACT_MAX_BYTES", 512*1024*1024, 16*1024*1024*1024)?,
            timeout:Duration::from_secs(get("RUNNER_ARTIFACT_TRANSFER_SECONDS", 120, 1800)?) })
    }
}

/// The access and lease proof never enter the jail, job descriptor or receipt.
pub(crate) struct Transfer<'a> {
    pub client: &'a reqwest::Client,
    pub base: &'a Url,
    pub registration: &'a str,
    pub access: &'a str,
    pub lease: &'a str,
    pub offer: &'a Value,
    pub limits: &'a Limits,
}
impl Transfer<'_> {
    fn request(&self, method: reqwest::Method, endpoint: &str) -> Result<reqwest::RequestBuilder> {
        let url = self.base.join(endpoint)?;
        crate::controller::validate_transport_url(&url)?;
        ensure!(url.origin() == self.base.origin(), "artifact controller origin changed");
        let mut proof = reqwest::header::HeaderValue::from_str(self.lease)?;
        proof.set_sensitive(true);
        Ok(self.client.request(method, url)
            .bearer_auth(self.access)
            .header("X-Runner-Version", "1")
            .header("X-Runner-Registration", self.registration)
            .header("X-Runner-Lease", proof)
            .header("X-Runner-Job", self.offer["job_key"].as_str().context("missing job key")?)
            .header("X-Runner-Attempt", self.offer["attempt_id"].as_str().context("missing attempt")?)
            .header("X-Runner-Request-Sha256", self.offer["request_sha256"].as_str().context("missing digest")?)
            .timeout(self.limits.timeout))
    }

    /// Download before sandbox execution into a runner-created private tree.
    /// A failed/cancelled future cannot leave a promoted partial input.
    pub(crate) async fn download(&self, root: &Path, manifest: &Manifest) -> Result<()> {
        ensure!(path_ok(&manifest.path) && manifest.bytes <= self.limits.bytes
            && manifest.sha256.len() == 64 && manifest.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && manifest.content_type.as_deref().is_none_or(type_ok),
            "invalid input artifact manifest");
        let target = root.join(&manifest.path);
        let parent = target.parent().context("missing artifact parent")?;
        std::fs::create_dir_all(parent)?;
        for try_no in 0..3 {
            let part = tempfile::NamedTempFile::new_in(parent)?;
            let mut file = tokio::fs::File::from_std(part.reopen()?);
            let attempt = async {
                let mut response = self.request(reqwest::Method::POST, "artifact/download")?
                    .json(manifest).send().await.map_err(|_| anyhow::anyhow!("artifact download unavailable"))?;
                if !response.status().is_success() {
                    return Err(TransferRejected(response.status().as_u16()).into());
                }
                if let Some(expected) = manifest.content_type.as_deref() {
                    ensure!(response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) == Some(expected), "artifact content type mismatch");
                }
                ensure!(response.content_length().is_none_or(|v| v == manifest.bytes), "artifact length mismatch");
                let mut ctx = Digest::new(&SHA256);
                let mut bytes = 0u64;
                while let Some(chunk) = response.chunk().await.map_err(|_| anyhow::anyhow!("artifact download interrupted"))? {
                    bytes = bytes.checked_add(chunk.len() as u64).context("artifact byte overflow")?;
                    ensure!(bytes <= manifest.bytes, "artifact exceeds declared length");
                    ctx.update(&chunk);
                    file.write_all(&chunk).await?;
                }
                ensure!(bytes == manifest.bytes && hex_digest(ctx.finish()) == manifest.sha256, "artifact integrity mismatch");
                file.flush().await?;
                file.sync_all().await?;
                Ok::<_,anyhow::Error>(())
            }.await;
            drop(file);
            match attempt {
                Ok(()) => { part.persist_noclobber(&target)?; return Ok(()); }
                Err(error) if try_no == 2 || error.downcast_ref::<TransferRejected>().is_some_and(|e| e.0 < 500) => return Err(error),
                Err(_) => {}
            }
        }
        unreachable!()
    }

    /// Retry identical transfer only. Controller must commit by attempt/path
    /// and digest idempotently and reject stale leases or changed content.
    pub(crate) async fn upload(&self, manifest: &Manifest, file: File) -> Result<()> {
        ensure!(manifest.bytes <= self.limits.bytes && path_ok(&manifest.path), "invalid output artifact");
        for try_no in 0..3 {
            // Reopen our still-owned fd, not an agent-supplied path. This
            // gives each HTTP retry an independent file description/cursor.
            let input = File::open(format!("/proc/self/fd/{}",file.as_raw_fd()))?;
            let original=file.metadata()?;
            let reopened=input.metadata()?;
            ensure!(reopened.dev()==original.dev() && reopened.ino()==original.ino()
                && reopened.is_file() && reopened.nlink()==1 && reopened.len()==manifest.bytes,
                "artifact changed before upload");
            let request = self.request(reqwest::Method::PUT, "artifact/upload")?
                .header("X-Runner-Artifact-Path", url::form_urlencoded::byte_serialize(manifest.path.as_bytes()).collect::<String>())
                .header("X-Runner-Artifact-Sha256", &manifest.sha256)
                .header(reqwest::header::CONTENT_TYPE, manifest.content_type.as_deref().unwrap_or("application/octet-stream"))
                .header(reqwest::header::CONTENT_LENGTH, manifest.bytes)
                .body(reqwest::Body::from(tokio::fs::File::from_std(input)));
            let result = async {
                let mut response = request.send().await.map_err(|_| anyhow::anyhow!("artifact upload unavailable"))?;
                if !response.status().is_success() {
                    return Err(TransferRejected(response.status().as_u16()).into());
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| anyhow::anyhow!("artifact acknowledgement interrupted"))? {
                    ensure!(bytes.len().saturating_add(chunk.len()) <= 4096, "artifact acknowledgement too large");
                    bytes.extend_from_slice(&chunk);
                }
                let expected = json!({"version":1,"accepted":true,"path":manifest.path,"sha256":manifest.sha256,"bytes":manifest.bytes});
                ensure!(crate::controller_jobs::parse_unique(std::str::from_utf8(&bytes)?)? == expected, "invalid artifact acknowledgement");
                Ok::<_,anyhow::Error>(())
            }.await;
            match result {
                Ok(()) => return Ok(()),
                Err(error) if try_no == 2 || error.downcast_ref::<TransferRejected>().is_some_and(|e| e.0 < 500) => return Err(error),
                Err(_) => {}
            }
        }
        unreachable!()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn declared_binary_is_hashed_without_reading_unlisted_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/video.bin"), [0, 1, 255]).unwrap();
        std::fs::write(root.path().join("ignored"), b"secret").unwrap();
        let (m, _) = collect(root.path(), "nested/video.bin", 32).await.unwrap();
        assert_eq!(m.bytes, 3);
        assert_eq!(m.sha256, "26a66b061e8f48f39927c312f25293959729eee95978e2892d49d3512a5cc092".to_owned());
        assert_eq!(m.path, "nested/video.bin");
    }

    #[tokio::test]
    async fn refuses_parent_and_leaf_symlinks_hardlinks_and_over_limit() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("data"), b"private").unwrap();
        symlink(outside.path(), root.path().join("escape")).unwrap();
        symlink(outside.path().join("data"), root.path().join("link")).unwrap();
        std::fs::hard_link(outside.path().join("data"), root.path().join("hard")).unwrap();
        for path in ["../data", "escape/data", "link", "hard"] {
            assert!(collect(root.path(), path, 64).await.is_err(), "accepted {path}");
        }
        std::fs::write(root.path().join("large"), [1; 65]).unwrap();
        assert!(collect(root.path(), "large", 64).await.is_err());
    }
    async fn request(socket: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut bytes = Vec::new();
        let header_end = loop {
            let mut buffer = [0;4096];
            let n = socket.read(&mut buffer).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&buffer[..n]);
            if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") { break pos + 4; }
            assert!(bytes.len() < 16384);
        };
        let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap().to_ascii_lowercase();
        let length = headers.lines().find_map(|line| line.strip_prefix("content-length:"))
            .unwrap().trim().parse::<usize>().unwrap();
        while bytes.len() < header_end + length {
            let mut chunk = [0u8;65536];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&chunk[..n]);
        }
        (headers, bytes[header_end..header_end+length].to_vec())
    }

    #[tokio::test]
    async fn streams_binary_and_retries_only_the_same_scoped_transfer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/runner/v1/", listener.local_addr().unwrap())).unwrap();
        let content = vec![0xA5; 5 * 1024 * 1024];
        let digest = hex_digest(ring::digest::digest(&SHA256, &content));
        let manifest = Manifest { path:"nested/payload.bin".into(), bytes:content.len() as u64,
            sha256:digest.clone(), content_type:Some("application/octet-stream".into()) };
        let payload = content.clone();
        let hash = digest.clone();
        let server = tokio::spawn(async move {
            for attempt in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (headers, body) = request(&mut socket).await;
                for expected in ["authorization: bearer bearer-fixture", "x-runner-lease: lease-fixture",
                    "x-runner-registration: reg", "x-runner-job: job", "x-runner-attempt: attempt"] {
                    assert!(headers.contains(expected), "missing correlation field {expected}");
                }
                if attempt < 2 {
                    assert!(headers.starts_with("post /runner/v1/artifact/download "));
                    let m: Manifest = serde_json::from_slice(&body).unwrap();
                    assert_eq!(m.sha256, hash);
                    let h = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",payload.len());
                    socket.write_all(h.as_bytes()).await.unwrap();
                    if attempt == 0 { socket.write_all(&payload[..65536]).await.unwrap(); }
                    else { socket.write_all(&payload).await.unwrap(); }
                } else {
                    assert!(headers.starts_with("put /runner/v1/artifact/upload "));
                    assert!(headers.contains(&format!("x-runner-artifact-sha256: {hash}")));
                    assert_eq!(body, payload);
                    if attempt == 3 {
                        let ack = json!({"version":1,"accepted":true,"path":"nested/payload.bin","sha256":hash,"bytes":payload.len()}).to_string();
                        let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",ack.len());
                        socket.write_all(h.as_bytes()).await.unwrap();
                        socket.write_all(ack.as_bytes()).await.unwrap();
                    }
                }
            }
        });
        let offer = json!({"job_key":"job","attempt_id":"attempt","request_sha256":"digest"});
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let limits = Limits { bytes:6*1024*1024, timeout:Duration::from_secs(5) };
        let transfer = Transfer { client:&client, base:&base, registration:"reg", access:"bearer-fixture", lease:"lease-fixture", offer:&offer, limits:&limits };
        let root = tempfile::tempdir().unwrap();
        transfer.download(root.path(), &manifest).await.unwrap();
        assert_eq!(std::fs::read(root.path().join(&manifest.path)).unwrap(), content);
        assert_eq!(std::fs::read_dir(root.path().join("nested")).unwrap().count(), 1);
        let (out, file) = collect(root.path(), &manifest.path, limits.bytes).await.unwrap();
        transfer.upload(&out, file).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn leased_download_is_consumed_as_native_attachment() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=Url::parse(&format!("http://{}/runner/v1/",listener.local_addr().unwrap())).unwrap();
        let bytes=b"\x89PNG\r\n\x1a\nfixture";
        let manifest=Manifest{path:"nested/attachment.png".into(),sha256:hex_digest(ring::digest::digest(&SHA256,bytes)),
            bytes:bytes.len() as u64,content_type:Some("image/png".into())};
        let expected=manifest.clone();
        let server=tokio::spawn(async move {
            let (mut socket,_)=listener.accept().await.unwrap();
            let (headers,body)=request(&mut socket).await;
            assert!(headers.starts_with("post /runner/v1/artifact/download "));
            assert!(headers.contains("x-runner-lease: lease-proof"));
            let got:Manifest=serde_json::from_slice(&body).unwrap();
            assert_eq!(got.sha256,expected.sha256);
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).as_bytes()).await.unwrap();
            socket.write_all(bytes).await.unwrap();
        });
        #[allow(deprecated)]
        let _=rustls::crypto::ring::default_provider().install_default();
        let client=reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let offer=json!({"job_key":"job","attempt_id":"attempt","request_sha256":"digest"});
        let limits=Limits{bytes:64,timeout:Duration::from_secs(5)};
        let transfer=Transfer{client:&client,base:&base,registration:"reg",access:"token",lease:"lease-proof",offer:&offer,limits:&limits};
        let scratch=crate::managed_jail::private_scratch("test-attachment").unwrap();
        transfer.download(scratch.path(),&manifest).await.unwrap();
        let (text,media)=crate::attachment_input::prepare(scratch.path(),&[manifest],"openai").unwrap();
        assert!(text.is_empty());
        assert_eq!(media[0].sdk_file().content().await.unwrap(),bytes);
        assert_eq!(media[0].claude_block()["source"]["data"],"iVBORw0KGgpmaXh0dXJl");
        let path=scratch.path().to_owned();
        drop(scratch);
        assert!(!path.exists());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_revoked_transfer_without_retry_or_partial_file() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/runner/v1/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = request(&mut socket).await;
            socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err());
        });
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let offer = json!({"job_key":"job","attempt_id":"attempt","request_sha256":"digest"});
        let limits = Limits{bytes:64,timeout:Duration::from_secs(1)};
        let transfer = Transfer{client:&client,base:&base,registration:"reg",access:"token",lease:"lease",offer:&offer,limits:&limits};
        let manifest = Manifest{path:"file".into(),sha256:"0".repeat(64),bytes:5,content_type:None};
        let root = tempfile::tempdir().unwrap();
        assert!(transfer.download(root.path(), &manifest).await.is_err());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn corrupt_download_is_never_promoted_and_fenced_upload_is_not_retried() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=Url::parse(&format!("http://{}/runner/v1/",listener.local_addr().unwrap())).unwrap();
        let server=tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket,_)=listener.accept().await.unwrap();
                let (headers,_)=request(&mut socket).await;
                assert!(headers.starts_with("post /runner/v1/artifact/download "));
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nwrong").await.unwrap();
            }
            let (mut socket,_)=listener.accept().await.unwrap();
            let (headers,body)=request(&mut socket).await;
            assert!(headers.starts_with("put /runner/v1/artifact/upload "));
            assert!(headers.to_ascii_lowercase().contains("x-runner-attempt: attempt"));
            assert_eq!(body,b"output");
            socket.write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(100),listener.accept()).await.is_err());
        });
        #[allow(deprecated)]
        let _=rustls::crypto::ring::default_provider().install_default();
        let client=reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let offer=json!({"job_key":"job","attempt_id":"attempt","request_sha256":"digest"});
        let limits=Limits{bytes:64,timeout:Duration::from_secs(1)};
        let transfer=Transfer{client:&client,base:&base,registration:"reg",access:"token",lease:"proof",offer:&offer,limits:&limits};
        let manifest=Manifest{path:"input.bin".into(),sha256:"0".repeat(64),bytes:5,content_type:None};
        let root=tempfile::tempdir().unwrap();
        assert!(transfer.download(root.path(),&manifest).await.is_err());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(),0);
        std::fs::write(root.path().join("out.bin"), b"output").unwrap();
        let (out,file)=collect(root.path(),"out.bin",64).await.unwrap();
        let error=transfer.upload(&out,file).await.unwrap_err();
        assert_eq!(error.downcast_ref::<TransferRejected>().unwrap().0,410);
        server.await.unwrap();
    }

}
