//! Reusable process-oriented AI agent runtime built on Laravel AI Rust.
//!
//! Use [`application`] to configure a Laravel application, [`execution::Job`]
//! and [`execution::execute`] for typed execution in its application context,
//! or [`run_cli`] for the standalone command interface.

mod bridge;
mod commands;
mod cli_agent;
mod cli_inference;
pub mod controller;
pub mod controller_jobs;
pub mod controller_guard;
pub mod controller_probe;
pub mod controller_transport;
pub mod execution;
mod state;

pub use bridge::{NativeTool, ToolDefinition};
pub use laravel_ai;

use laravel::{Application, foundation::ApplicationBuilder};
use laravel_ai::{AiConfig, AiServiceProvider};
use std::process::ExitCode;

/// Configure a runtime application, including its command registry and provider configuration.
///
/// A dedicated worker process may set `RUNNER_PROVIDER_CONFIG` to a private
/// provider configuration file before starting the application.
pub fn application() -> ApplicationBuilder {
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

/// Boot the standalone command interface using the current process arguments.
/// Call this from a synchronous entrypoint before starting another Tokio runtime.
pub fn run_cli() -> ExitCode {
    application().run()
}
