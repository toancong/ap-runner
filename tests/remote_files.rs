//! Remote files are fetched only from public addresses, with redirects checked and the size
//! capped: `UntrustedUrl`.

use std::net::IpAddr;

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::{AiServiceProvider, Transcription, files, untrusted_url};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .with_config(|config, _| {
            config.section_mut::<laravel_ai::AiConfig>().remote_files.max_size = 1;
        })
        .create()
}

fn resolve_hosts() {
    untrusted_url::resolve_using(Some(|host: &str| -> Vec<IpAddr> {
        match host {
            "files.example.com" => vec!["93.184.216.34".parse().unwrap()],
            "internal.example.com" => vec!["10.0.0.5".parse().unwrap()],
            _ => Vec::new(),
        }
    }));
}

async fn transcribe(url: &str) -> laravel::Result<String> {
    let response = Transcription::of(files::Audio::from_url(url)).await?;
    Ok(response.text)
}

#[laravel::test(app = create)]
async fn public_files_are_fetched(_app: Application) -> laravel::Result<()> {
    resolve_hosts();
    let http = client::fake()
        .with(
            "files.example.com/*",
            client::response()
                .body(b"ID3audio".to_vec())
                .header("Content-Type", "audio/mpeg"),
        )
        .with("api.openai.com/*", json!({ "text": "Fetched." }));

    assert_eq!(transcribe("https://files.example.com/a.mp3").await?, "Fetched.");
    http.assert_sent(|request| request.has_file("file", "audio.mp3"));
    Ok(())
}

#[laravel::test(app = create)]
async fn private_hosts_and_addresses_are_refused(_app: Application) {
    resolve_hosts();
    let _http = client::fake()
        .with(
            "files.example.com/redirect",
            client::response()
                .status(302)
                .header("Location", "http://169.254.169.254/latest"),
        )
        .with("*", client::response().body("secret"));

    for (url, message) in [
        ("ftp://files.example.com/a.mp3", "must use http or https."),
        ("http://localhost/a.mp3", "points to a blocked host."),
        ("http://printer.local/a.mp3", "points to a blocked host."),
        ("http://127.0.0.1/a.mp3", "points to a blocked address."),
        ("http://[::1]/a.mp3", "points to a blocked address."),
        ("http://internal.example.com/a.mp3", "points to a blocked address."),
        ("http://nowhere.example.com/a.mp3", "host could not be resolved."),
        ("https://files.example.com/redirect", "points to a blocked address."),
    ] {
        let error = transcribe(url).await.unwrap_err().to_string();
        assert!(error.ends_with(message), "{url}: {error}");
    }
}

#[laravel::test(app = create)]
async fn files_over_the_size_limit_are_refused(_app: Application) {
    resolve_hosts();
    let _http = client::fake().with("files.example.com/*", client::response().body(vec![b'a'; 2048]));

    let error = transcribe("https://files.example.com/big.mp3")
        .await
        .unwrap_err()
        .to_string();

    assert_eq!(
        error,
        "The remote file URL [https://files.example.com/big.mp3] exceeds the maximum size of 1 kilobytes."
    );
}

#[laravel::test(app = create)]
async fn endless_redirects_are_refused(_app: Application) {
    resolve_hosts();
    let _http = client::fake().with(
        "files.example.com/*",
        client::response().status(302).header("Location", "/again"),
    );

    let error = transcribe("https://files.example.com/loop")
        .await
        .unwrap_err()
        .to_string();

    assert_eq!(error, "The remote file URL redirected too many times.");
}
