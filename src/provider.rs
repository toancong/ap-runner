//! The service provider: `AiServiceProvider`.

use laravel::config::{Config, Env};
use laravel::foundation::ServiceProvider;

laravel::db::migrations!(fn migrations = "database/migrations");

/// Registers the [`AiConfig`](crate::AiConfig) section, read from the environment like
/// `config/ai.php`, the conversation migrations and the [console commands](crate::console):
///
/// ```ignore
/// use laravel_ai::AiServiceProvider;
///
/// Application::configure()
///     .with_providers(|providers| {
///         providers.add(AiServiceProvider);
///     })
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct AiServiceProvider;

impl ServiceProvider for AiServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut laravel::container::Registrar) {
        // The conversation tables, as PHP's package migration creates them.
        app.migrations().add(migrations());
        // The `make:agent`, `make:tool`, `make:agent-middleware` and `agent:chat` commands.
        app.discover(env!("CARGO_CRATE_NAME"));
    }
}
