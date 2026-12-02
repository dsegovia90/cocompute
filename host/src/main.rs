mod backend;
mod connection;
mod handlers;
mod ollama;
mod openai;
mod update;

use clap::Parser;
use ollama_rs::Ollama;

use backend::{Backend, BackendKind};
use connection::{connect_and_serve, fetch_orchestrator_id};
use openai::OpenAiClient;
use update::{check_for_update, perform_update};

#[derive(Parser, Debug)]
#[command(name = "cocompute-host", version)]
struct Args {
    /// Which API the local model server speaks
    #[arg(long, value_enum, default_value = "ollama", env = "COCOMPUTE_BACKEND")]
    backend: BackendKind,

    /// Ollama server URL
    #[arg(long, default_value = "http://localhost", env = "OLLAMA_URL")]
    ollama_url: String,

    /// Ollama server port
    #[arg(long, default_value = "11434", env = "OLLAMA_PORT")]
    ollama_port: u16,

    /// Base URL of an OpenAI-compatible server, including the version segment
    /// (e.g. http://localhost:8080/v1). Required with --backend openai
    #[arg(
        long,
        env = "COCOMPUTE_OPENAI_URL",
        required_if_eq("backend", "openai")
    )]
    openai_url: Option<String>,

    /// API key sent as a bearer token to the OpenAI-compatible server, if it needs one.
    /// Prefer the environment variable so the key stays out of the process list
    #[arg(long, env = "COCOMPUTE_OPENAI_API_KEY", hide_env_values = true)]
    openai_api_key: Option<String>,

    /// Orchestrator HTTP URL for discovery (e.g. http://192.168.1.100:3000)
    #[arg(long, env = "COCOMPUTE_ORCHESTRATOR_URL")]
    orchestrator_url: String,

    /// Orchestrator endpoint ID (optional — fetched from orchestrator if not provided)
    #[arg(long, env = "COCOMPUTE_ORCHESTRATOR_ID")]
    orchestrator_id: Option<String>,

    /// One-time setup token for pool registration
    #[arg(long, env = "COCOMPUTE_SETUP_TOKEN")]
    setup_token: Option<String>,

    /// Automatically check for updates on startup
    #[arg(long, default_value = "false", env = "COCOMPUTE_AUTO_UPDATE")]
    auto_update: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Check for and install updates from the orchestrator
    SelfUpdate,
    /// Start the host (default)
    Run,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();

    tracing::info!("cocompute-host v{}", env!("CARGO_PKG_VERSION"));

    let orchestrator_url = args.orchestrator_url.clone();

    // Handle self-update subcommand
    if matches!(args.command, Some(Command::SelfUpdate)) {
        tracing::info!("checking for updates from {}", orchestrator_url);
        match check_for_update(&orchestrator_url).await? {
            Some(new_version) => {
                let local = env!("CARGO_PKG_VERSION");
                tracing::info!("update available: {local} → {new_version}");
                perform_update(&orchestrator_url).await?;
            }
            None => {
                tracing::info!("already on latest version ({})", env!("CARGO_PKG_VERSION"));
            }
        }
        return Ok(());
    }

    // Auto-update check on startup
    if args.auto_update {
        tracing::info!("checking for updates...");
        maybe_update_and_reexec(&orchestrator_url).await?;
    }

    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
        .bind()
        .await?;

    tracing::info!("host endpoint id: {:?}", endpoint.addr().id);

    // Persistent host identity — survives restarts, unlike the ephemeral iroh endpoint_id
    let host_id = load_or_create_host_id().await?;
    tracing::info!("host_id: {host_id}");

    let backend = build_backend(&args)?;

    // Connect to orchestrator with reconnection loop
    let mut cached_id: Option<String> = args.orchestrator_id.clone();
    let mut setup_token: Option<String> = args.setup_token.clone();

    const FAILURES_BEFORE_UPDATE_CHECK: u32 = 6;
    let mut consecutive_failures: u32 = 0;

    loop {
        let orchestrator_id = match &cached_id {
            Some(id) => id.clone(),
            None => {
                tracing::info!(
                    "fetching orchestrator endpoint ID from {}",
                    orchestrator_url
                );
                match fetch_orchestrator_id(&orchestrator_url).await {
                    Ok(id) => {
                        tracing::info!("orchestrator endpoint ID: {id}");
                        cached_id = Some(id.clone());
                        id
                    }
                    Err(e) => {
                        tracing::error!("failed to fetch orchestrator ID: {e}");
                        tracing::info!("retrying in 5 seconds...");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        continue;
                    }
                }
            }
        };

        let attempt_start = std::time::Instant::now();
        match connect_and_serve(
            &endpoint,
            &orchestrator_id,
            backend.clone(),
            setup_token.take(),
            host_id.clone(),
        )
        .await
        {
            Ok(()) => break,
            Err(e) => {
                tracing::error!("disconnected from orchestrator: {e}");
                cached_id = None;

                if attempt_start.elapsed() >= std::time::Duration::from_secs(30) {
                    consecutive_failures = 0;
                } else {
                    consecutive_failures += 1;
                }

                if args.auto_update
                    && consecutive_failures > 0
                    && consecutive_failures % FAILURES_BEFORE_UPDATE_CHECK == 0
                {
                    tracing::warn!(
                        "{consecutive_failures} consecutive connection failures; checking for a host update"
                    );
                    maybe_update_and_reexec(&orchestrator_url).await?;
                }

                tracing::info!("reconnecting in 5 seconds...");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        }
    }

    Ok(())
}

/// Build the model-server client selected by `--backend`.
fn build_backend(args: &Args) -> anyhow::Result<Backend> {
    match args.backend {
        BackendKind::Ollama => {
            tracing::info!(
                "backend: Ollama at {}:{}",
                args.ollama_url,
                args.ollama_port
            );
            Ok(Backend::Ollama(Ollama::new(
                args.ollama_url.clone(),
                args.ollama_port,
            )))
        }
        BackendKind::Openai => {
            let url = args
                .openai_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--openai-url is required with --backend openai"))?;
            let client = OpenAiClient::new(url, args.openai_api_key.clone())?;
            tracing::info!(
                "backend: OpenAI-compatible server at {} (api key {})",
                client.base_url(),
                if client.has_api_key() {
                    "set"
                } else {
                    "not set"
                }
            );
            if client.sends_key_over_plain_http() {
                tracing::warn!(
                    "the backend API key is sent unencrypted to {}. Use https, or run the host on the same machine as the server",
                    client.base_url()
                );
            }
            Ok(Backend::OpenAi(client))
        }
    }
}

/// Check the orchestrator for a newer signed host binary and, if one exists,
/// verify + install it and re-exec into it. Used on startup and mid-run after
/// repeated connection failures, so a wire-breaking orchestrator upgrade the
/// running binary can no longer talk to can still self-heal (the update path is
/// plain HTTP, independent of the broken iroh transport). Returns Ok(()) when
/// nothing was applied and the caller should keep running the current binary;
/// on a successful update it re-execs and never returns.
async fn maybe_update_and_reexec(orchestrator_url: &str) -> anyhow::Result<()> {
    match check_for_update(orchestrator_url).await {
        Ok(Some(new_version)) => {
            let local = env!("CARGO_PKG_VERSION");
            tracing::info!("update available: {local} -> {new_version}. updating...");
            match perform_update(orchestrator_url).await {
                Ok(exe) => {
                    tracing::info!("update installed. restarting...");
                    // Re-exec ourselves with the same args, at the path the
                    // update was installed to.
                    let argv: Vec<String> = std::env::args().collect();
                    let err = exec::execvp(&exe, &argv);
                    anyhow::bail!("failed to restart after update: {err}");
                }
                Err(e) => {
                    tracing::warn!("auto-update failed: {e}. continuing with current version.");
                }
            }
        }
        Ok(None) => {
            tracing::info!("up to date ({})", env!("CARGO_PKG_VERSION"));
        }
        Err(e) => {
            tracing::warn!("update check failed: {e}. continuing with current version.");
        }
    }
    Ok(())
}

/// Load or create a persistent host_id at ~/.cocompute/host_id.
async fn load_or_create_host_id() -> anyhow::Result<String> {
    let dir = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine home directory"))?
        .join(".cocompute");
    tokio::fs::create_dir_all(&dir).await?;

    let path = dir.join("host_id");
    match tokio::fs::read_to_string(&path).await {
        Ok(id) => {
            let id = id.trim().to_string();
            if !id.is_empty() {
                return Ok(id);
            }
        }
        Err(_) => {}
    }

    let id = uuid::Uuid::new_v4().to_string();
    tokio::fs::write(&path, &id).await?;
    tracing::info!("generated new host_id at {}", path.display());
    Ok(id)
}

#[cfg(test)]
mod tests {
    use crate::ollama::ollama_model_name;

    #[test]
    fn ollama_model_name_strips_dev_suffix() {
        assert_eq!(ollama_model_name("llama3:latest@dev"), "llama3:latest");
    }

    #[test]
    fn ollama_model_name_passthrough_without_suffix() {
        assert_eq!(ollama_model_name("llama3:latest"), "llama3:latest");
    }
}
