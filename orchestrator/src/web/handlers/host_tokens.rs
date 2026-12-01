use axum::{
    extract::State,
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use leptos::prelude::*;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serde::Deserialize;

use crate::{
    auth::{self, CurrentUser},
    db::entities::{host_pool_memberships, hosts},
    web::components::*,
    AppState,
};

/// Default URL suggested for an OpenAI-compatible server.
const DEFAULT_OPENAI_URL: &str = "http://localhost:8080/v1";

/// One choice in the "what runs your models" selector on the Add Host page.
#[component]
fn BackendOption(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    #[prop(optional)] checked: bool,
) -> impl IntoView {
    view! {
        <label class="flex items-center gap-3 rounded-lg bg-[#111118] border border-[#27272A] px-3.5 py-3 cursor-pointer has-[:checked]:border-indigo-500 has-[:checked]:border-2">
            <input id={id} type="radio" name="backend" checked={checked} class="peer sr-only" onchange="updateCmds()"/>
            // Unselected circle
            <span class="w-5 h-5 rounded-full bg-[#27272A] border border-[#3F3F46] flex items-center justify-center shrink-0 peer-checked:hidden"></span>
            // Selected circle
            <span class="w-5 h-5 rounded-full bg-indigo-500 hidden items-center justify-center shrink-0 peer-checked:flex">
                <span class="w-2 h-2 rounded-full bg-white"></span>
            </span>
            <div class="flex flex-col gap-0.5">
                <span class="text-white text-sm font-medium">{title}</span>
                <span class="text-[#52525B] text-xs">{description}</span>
            </div>
        </label>
    }
}

#[component]
fn HostTokenPage(token: String, endpoint_id: String, base_url: String, is_dev: bool) -> impl IntoView {
    let install_url = format!("{base_url}/install.sh");
    let dev_base_cmd = format!(
        "cargo run -p cocompute_host -- --orchestrator-url {base_url} --setup-token {token}"
    );
    // The commands as first rendered, for the default choice (an OpenAI-compatible
    // server at the suggested URL, no key). The script below rebuilds them on input.
    let initial_cmd = format!(
        "curl -sSf {install_url} | bash -s -- --token {token} --openai-url {DEFAULT_OPENAI_URL}"
    );
    let initial_dev_cmd = format!("{dev_base_cmd} --backend openai --openai-url {DEFAULT_OPENAI_URL}");
    view! {
        <Base title="cocompute · host setup">
            <PageShell>
                <div class="max-w-2xl mx-auto px-6 py-10">
                    <div class="rounded-xl bg-[#16161E] border border-[#27272A] p-8 flex flex-col gap-6">
                        <div>
                            <h1 class="text-white text-xl font-bold">"Add Host"</h1>
                            <p class="text-[#71717A] text-sm mt-1">"Register a new machine to your account"</p>
                        </div>

                        // Which server runs the models on this machine
                        <div class="flex flex-col gap-2">
                            <p class="text-[#A1A1AA] text-xs font-medium">"What runs your models on this machine?"</p>
                            <BackendOption
                                id="backend-openai"
                                title="OpenAI-compatible server"
                                description="llama.cpp, vLLM, LM Studio, Radiance and anything else that serves /v1/chat/completions"
                                checked=true
                            />
                            <BackendOption
                                id="backend-ollama"
                                title="Ollama"
                                description="A local or remote Ollama instance"
                            />
                        </div>

                        // OpenAI-compatible server config
                        <div id="openai-fields" class="flex flex-col gap-2">
                            <p class="text-[#A1A1AA] text-xs font-medium">"Server URL, including /v1"</p>
                            <input
                                id="openai-url"
                                type="text"
                                placeholder=DEFAULT_OPENAI_URL
                                class="h-8 rounded-lg bg-[#111118] border border-[#27272A] px-3 text-white text-xs placeholder-[#3F3F46] outline-none focus:border-indigo-500 transition"
                                oninput="updateCmds()"
                            />
                            <label class="flex items-center gap-2 text-[#A1A1AA] text-xs cursor-pointer mt-1">
                                <input id="openai-key" type="checkbox" class="accent-indigo-500" onchange="updateCmds()"/>
                                "My server requires an API key"
                            </label>
                            <p id="openai-key-hint" class="text-[#52525B] text-xs" style="display:none">
                                "Replace YOUR_SERVER_KEY in the command with your server's key before you run it. The key is stored on that machine only and is never sent to cocompute."
                            </p>
                        </div>

                        // Ollama config (optional)
                        <div id="ollama-fields" class="flex flex-col gap-2" style="display:none">
                            <p class="text-[#A1A1AA] text-xs font-medium">"Ollama location (optional, for remote Ollama instances)"</p>
                            <div class="flex gap-2">
                                <input
                                    id="ollama-url"
                                    type="text"
                                    placeholder="http://localhost"
                                    class="h-8 flex-1 rounded-lg bg-[#111118] border border-[#27272A] px-3 text-white text-xs placeholder-[#3F3F46] outline-none focus:border-indigo-500 transition"
                                    oninput="updateCmds()"
                                />
                                <input
                                    id="ollama-port"
                                    type="text"
                                    placeholder="11434"
                                    class="h-8 w-24 rounded-lg bg-[#111118] border border-[#27272A] px-3 text-white text-xs placeholder-[#3F3F46] outline-none focus:border-indigo-500 transition"
                                    oninput="updateCmds()"
                                />
                            </div>
                        </div>

                        // Install command
                        <div>
                            <p class="text-[#A1A1AA] text-sm mb-3">"Run this command on the machine you want to add:"</p>
                            <div id="curl-cmd" class="bg-[#111118] border border-[#27272A] rounded-lg p-4 font-mono text-xs text-[#67e8f9] break-all select-all">
                                {initial_cmd}
                            </div>
                        </div>

                        {is_dev.then(|| view! {
                            <div>
                                <p class="text-[#A1A1AA] text-sm mb-3">"Or run from source (dev):"</p>
                                <div id="dev-cmd" class="bg-[#111118] border border-[#27272A] rounded-lg p-4 font-mono text-xs text-amber-400 break-all select-all">
                                    {initial_dev_cmd}
                                </div>
                            </div>
                        })}

                        <div class="text-[#52525B] text-xs">
                            <p>"This token expires in 1 hour and can only be used once."</p>
                            <p class="mt-1">"Once registered, you can add the host to any of your pools from the dashboard."</p>
                        </div>
                        <a href="/dashboard" class="text-indigo-500 text-sm font-medium hover:underline">"Back to dashboard"</a>
                    </div>
                </div>

                <script>{format!(r#"
                    var installUrl = `{install_url}`;
                    var token = `{token}`;
                    var devCmd = `{dev_base_cmd}`;
                    var defaultOpenaiUrl = `{DEFAULT_OPENAI_URL}`;
                    function updateCmds() {{
                        var openai = document.getElementById('backend-openai').checked;
                        document.getElementById('openai-fields').style.display = openai ? '' : 'none';
                        document.getElementById('ollama-fields').style.display = openai ? 'none' : '';
                        var env = '';
                        var extra = '';
                        var devExtra = '';
                        if (openai) {{
                            var serverUrl = document.getElementById('openai-url').value.trim() || defaultOpenaiUrl;
                            var needsKey = document.getElementById('openai-key').checked;
                            document.getElementById('openai-key-hint').style.display = needsKey ? '' : 'none';
                            if (needsKey) env = 'COCOMPUTE_OPENAI_API_KEY=YOUR_SERVER_KEY ';
                            extra = ' --openai-url ' + serverUrl;
                            devExtra = ' --backend openai --openai-url ' + serverUrl;
                        }} else {{
                            var url = document.getElementById('ollama-url').value.trim();
                            var port = document.getElementById('ollama-port').value.trim();
                            if (url) extra += ' --ollama-url ' + url;
                            if (port) extra += ' --ollama-port ' + port;
                            devExtra = extra;
                        }}
                        document.getElementById('curl-cmd').textContent =
                            'curl -sSf ' + installUrl + ' | ' + env + 'bash -s -- --token ' + token + extra;
                        var dev = document.getElementById('dev-cmd');
                        if (dev) dev.textContent = env + devCmd + devExtra;
                    }}
                "#)}</script>
            </PageShell>
        </Base>
    }
}

/// Generate a one-time host setup token that ties a host to the current user.
pub async fn create_host_token(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Response {
    let raw_token = auth::generate_api_key();
    let token_hash = auth::hash_key(&raw_token);

    let host_token = crate::db::entities::host_tokens::ActiveModel {
        token_hash: Set(token_hash),
        user_id: Set(user.id),
        created_at: Set(chrono::Utc::now()),
        expires_at: Set(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..Default::default()
    };

    if let Err(e) = host_token.insert(&state.db).await {
        tracing::error!("failed to create host token: {e}");
        return Redirect::to("/dashboard").into_response();
    }

    Html(crate::web::render(HostTokenPage(HostTokenPageProps {
        token: raw_token,
        endpoint_id: state.endpoint_id.clone(),
        base_url: state.base_url.clone(),
        is_dev: cfg!(debug_assertions),
    })).0).into_response()
}

#[derive(Deserialize)]
pub struct RenameHostForm {
    pub name: String,
}

/// Rename a host. Requires host ownership.
pub async fn rename_host(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    axum::extract::Path(endpoint_id): axum::extract::Path<String>,
    Form(form): Form<RenameHostForm>,
) -> Response {
    let host = hosts::Entity::find()
        .filter(hosts::Column::EndpointId.eq(&endpoint_id))
        .filter(hosts::Column::IsActive.eq(true))
        .one(&state.db)
        .await;

    let host = match host {
        Ok(Some(h)) if h.user_id == Some(user.id) => h,
        _ => return Redirect::to("/dashboard").into_response(),
    };

    let name = form.name.trim().to_string();
    let name = if name.is_empty() { None } else { Some(name) };

    let mut active: hosts::ActiveModel = host.into();
    active.name = Set(name);
    let _ = active.update(&state.db).await;

    Redirect::to("/dashboard?saved=true").into_response()
}

/// Deregister a host (soft delete). Cascade soft-deletes the host's pool
/// memberships and evicts the host from the in-memory HostManager so /v1/*
/// stops routing requests to it. Owner re-installs to register fresh.
pub async fn deactivate_host(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    axum::extract::Path(endpoint_id): axum::extract::Path<String>,
) -> Response {
    let host = hosts::Entity::find()
        .filter(hosts::Column::EndpointId.eq(&endpoint_id))
        .filter(hosts::Column::IsActive.eq(true))
        .one(&state.db)
        .await;

    let host = match host {
        Ok(Some(h)) if h.user_id == Some(user.id) => h,
        _ => return Redirect::to("/dashboard").into_response(),
    };

    // Cascade: soft-delete every active pool membership for this host.
    let memberships = host_pool_memberships::Entity::find()
        .filter(host_pool_memberships::Column::HostEndpointId.eq(&endpoint_id))
        .filter(host_pool_memberships::Column::IsActive.eq(true))
        .all(&state.db)
        .await
        .unwrap_or_default();
    for m in memberships {
        let mut active: host_pool_memberships::ActiveModel = m.into();
        active.is_active = Set(false);
        if let Err(e) = active.update(&state.db).await {
            tracing::error!("failed to deactivate host membership: {e}");
        }
    }

    let mut active: hosts::ActiveModel = host.into();
    active.is_active = Set(false);
    if let Err(e) = active.update(&state.db).await {
        tracing::error!("failed to deactivate host: {e}");
        return Redirect::to("/dashboard?error=update_failed").into_response();
    }

    // Boot from in-memory HostManager so /v1/* stops routing immediately.
    state.hosts.unregister(&endpoint_id).await;

    Redirect::to("/dashboard?saved=true").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_page() -> String {
        crate::web::render(HostTokenPage(HostTokenPageProps {
            token: "tok_123".to_string(),
            endpoint_id: "endpoint".to_string(),
            base_url: "https://example.test".to_string(),
            is_dev: true,
        }))
        .0
    }

    #[test]
    fn add_host_page_defaults_to_the_openai_compatible_backend() {
        let html = render_page();
        assert!(html.contains(
            "curl -sSf https://example.test/install.sh | bash -s -- --token tok_123 --openai-url http://localhost:8080/v1"
        ));
        assert!(html.contains("--setup-token tok_123 --backend openai --openai-url http://localhost:8080/v1"));
        // The Ollama fields are still there, hidden until that option is chosen.
        assert!(html.contains("id=\"ollama-fields\""));
        assert!(html.contains("id=\"backend-ollama\""));
    }

    #[test]
    fn add_host_page_never_asks_for_the_server_key() {
        let html = render_page();
        // The key is a placeholder the user fills in on their own machine.
        assert!(html.contains("YOUR_SERVER_KEY"));
        assert!(!html.contains("type=\"password\""));
    }
}
