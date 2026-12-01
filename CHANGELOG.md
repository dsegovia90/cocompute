# Changelog

All notable changes to cocompute will be documented in this file.

## [0.9.0] - 2026-12-01

### Added
- OpenAI-compatible backend for the host. `--backend openai --openai-url http://localhost:8080/v1` serves models from any server that speaks the OpenAI API (llama.cpp, vLLM, LM Studio, Radiance and others) instead of Ollama. An optional bearer key for the server is read from `COCOMPUTE_OPENAI_API_KEY` (or `--openai-api-key`). Chat, streaming, thinking, tool calls (streamed, unlike the Ollama path), images and embeddings are supported. Ollama stays the default.
- The dashboard's "Add Host" page now asks what runs your models and builds the matching install command. The OpenAI-compatible server is the default choice; Ollama is one click away. The server key is never typed into the page: the command carries a `YOUR_SERVER_KEY` placeholder to fill in on your own machine.
- Installer flags `--backend`, `--openai-url` and `--openai-api-key`. The key is written to `~/.cocompute/backend.env` with owner-only permissions and loaded by the service, so it stays out of the process list.

### Changed
- Landing page, quickstart, signup hint and README now describe the host as working with any OpenAI-compatible server, with Ollama as one option. The host binary and the installer still default to Ollama when no backend is given, so existing hosts keep working after an update.

## [0.7.2] - 2026-06-02

### Changed
- Reframed the landing page around the core job: safely exposing your local model as an OpenAI-API-compatible endpoint. New code-first hero shows the one-line host command alongside a connection card (base URL + key) listing compatible tools (Open WebUI, AnythingLLM, Jan, LibreChat, LangChain, Continue, n8n).
- Renamed the public signup route from `/beta` to `/signup`. The old `/beta` link still redirects, so existing links keep working. Signup page, verification emails, and login copy no longer say "beta" now that signup is open.
- Replaced em-dashes across the codebase with commas, and page titles with a middle-dot separator (`cocompute · X`), per project style.

### Added
- Reusable `CodeBlock` (with copy-to-clipboard) and `CodeWindow` UI components for rendering commands and code.
- A "Why we built cocompute" section on the landing page explaining the mission: make open models easy to run, and build toward an open compute marketplace.

### Removed
- Dead `waitlist_email` template and stale waitlist copy.

## [0.5.5] - 2026-04-03

### Changed
- Split `host/src/main.rs` into focused modules: `connection`, `handlers`, `ollama`, `update`
- Split `orchestrator/src/main.rs` into `proxy` and `routes/{chat, embeddings, models, stats, system}`
- Split `orchestrator/src/db/migration.rs` into individual migration files under `migrations/`
- Extract shared Ollama conversion helpers (`convert_messages`, `convert_tools`, `convert_tool_calls`) into reusable functions

### Removed
- Tool artifacts (`.pi/`, `context.md`) from version control
