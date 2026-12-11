mod bridge;
mod commands;
mod execution;
mod state;

use laravel::{Application, foundation::ApplicationBuilder};
use laravel_ai::{AiConfig, AiServiceProvider};
use std::process::ExitCode;

fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|p| { p.add(AiServiceProvider); })
        // The framework auto-discovers the `app` crate, not a custom binary crate.
        .with_services(|registrar| { registrar.discover(env!("CARGO_CRATE_NAME")); })
        .with_config(|config, _| {
            // Each worker has its own process and immutable provider configuration.
            if let Ok(path) = std::env::var("RUNNER_PROVIDER_CONFIG") {
                let provider = match execution::load_provider(std::path::Path::new(&path)) {
                    Ok(provider) => provider,
                    Err(_) => {
                        eprintln!("Invalid worker provider configuration");
                        std::process::exit(2);
                    }
                };
                let ai = config.section_mut::<AiConfig>();
                ai.providers.clear();
                ai.providers.insert("worker".into(), provider);
                ai.default = "worker".into();
            }
        })
}

fn main() -> ExitCode {
    configure().run()
}
