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
mod managed_jail;
mod managed_network;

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
    worker_application(None)
}

fn worker_application(managed: Option<laravel_ai::ProviderConfig>) -> ApplicationBuilder {
    Application::configure()
        .with_providers(|p| { p.add(AiServiceProvider); })
        // The framework auto-discovers the `app` crate, not a custom binary crate.
        .with_services(|registrar| { registrar.discover(env!("CARGO_CRATE_NAME")); })
        .with_config(move |config, _| {
            // Remote API workers read exactly one bounded profile from a
            // private inherited pipe before boot; local workers retain the
            // existing private-file interface.
            let provider = managed.clone().or_else(|| {
                std::env::var("RUNNER_PROVIDER_CONFIG").ok().map(|path| {
                    match execution::load_provider(std::path::Path::new(&path)) {
                        Ok(provider) => provider,
                        Err(_) => {
                            eprintln!("Invalid worker provider configuration");
                            std::process::exit(2);
                        }
                    }
                })
            });
            if let Some(provider) = provider {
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
    if std::env::var("RUNNER_PROVIDER_STDIN").as_deref() != Ok("1") {
        return application().run();
    }
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("execute-job"))
        || std::env::var_os("RUNNER_PROVIDER_CONFIG").is_some()
    {
        eprintln!("Invalid isolated worker invocation");
        return ExitCode::from(2);
    }
    match execution::managed_provider(std::io::stdin().lock()) {
        Ok(profile) => worker_application(Some(profile)).run(),
        Err(_) => {
            eprintln!("Invalid isolated worker provider configuration");
            ExitCode::from(2)
        }
    }
}
