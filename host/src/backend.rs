//! The local model server the host forwards inference requests to.

use ollama_rs::Ollama;

use crate::openai::OpenAiClient;

/// Which API the local model server speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum BackendKind {
    /// Ollama's native API (the default).
    Ollama,
    /// Any OpenAI-compatible server: llama.cpp, vLLM, LM Studio, Radiance, ...
    Openai,
}

/// A connected model server.
#[derive(Clone)]
pub(crate) enum Backend {
    Ollama(Ollama),
    OpenAi(OpenAiClient),
}

impl Backend {
    /// Human-readable name for logs.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Backend::Ollama(_) => "Ollama",
            Backend::OpenAi(_) => "OpenAI-compatible backend",
        }
    }

    /// Names of the models the server currently offers.
    pub(crate) async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Backend::Ollama(ollama) => Ok(ollama
                .list_local_models()
                .await
                .map_err(|e| anyhow::anyhow!("failed to list ollama models: {e}"))?
                .into_iter()
                .map(|m| m.name)
                .collect()),
            Backend::OpenAi(client) => client.list_models().await,
        }
    }
}
