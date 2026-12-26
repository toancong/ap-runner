//! Reusable process-oriented AI agent runtime built on Laravel AI Rust.
//!
//! Use [`application`] to configure a Laravel application, [`execution::Job`]
//! and [`execution::execute`] for typed execution in its application context,
//! or [`run_cli`] for the standalone command interface.

mod bridge;
mod native_mcp;
mod artifact_transfer;
mod attachment_input;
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
mod resources;
mod observability;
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
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("mcp-stdio")) {
        if std::env::args_os().count()!=2 || native_mcp::run().is_err() {
            eprintln!("Managed MCP transport unavailable");
            return ExitCode::from(2);
        }
        return ExitCode::SUCCESS;
    }
    if std::env::var("RUNNER_PROVIDER_STDIN").as_deref() != Ok("1") {
        if let Some(status) = service_user_command() { return status; }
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

// Native operation on the default state must use the same dedicated user as
// systemd. Root setup/service control stays root; custom state paths and
// compatibility diagnostics keep their explicit operator-selected identity.
fn service_user_command() -> Option<ExitCode> {
    if unsafe { libc::geteuid() } != 0 { return None; }
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let command = arguments.first()?.to_str()?;
    if !matches!(command, "register" | "unregister" | "configure" | "status" | "doctor" | "daemon")
        || arguments.iter().any(|arg| arg == "--help" || arg == "-h") {
        return None;
    }
    let mut state = None;
    for (index, arg) in arguments.iter().enumerate() {
        if arg == "--state" { state = arguments.get(index + 1).map(|v| v.to_string_lossy()); }
        else if let Some(value) = arg.to_str().and_then(|v| v.strip_prefix("--state=")) { state = Some(value.into()); }
    }
    if state.as_deref().is_some_and(|value| std::path::Path::new(value) != std::path::Path::new("/var/lib/ap-runner")) { return None; }
    let result = std::env::current_exe().and_then(|binary| std::process::Command::new("/usr/sbin/runuser")
        .args(["-u", "ap-runner", "--"]).arg(binary).args(&arguments).status());
    Some(match result {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(_) => { eprintln!("Run setup first or execute this command as the dedicated Runner user."); ExitCode::FAILURE }
    })
}
