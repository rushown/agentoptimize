use crate::peer::Peer;
use crate::transform::{self, Ctx, Transformed};
use crate::usage::UsageTap;
use crate::{gemini, openai};
use anyhow::{Context, Result};
use ao_core::{blobs, ledger, pricing, Config, Db};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longer than any provider cache lifetime (1 h max), so dropping an entry idle
/// for this long cannot invalidate a live cached prefix.
const MEMO_IDLE: Duration = Duration::from_secs(2 * 3600);

type MemoEntry = (Instant, Option<String>);

pub struct AppState {
    pub cfg: Arc<Config>,
    pub db: Db,
    http: reqwest::Client,
    /// Memory block per (project, conversation), with the time it was last used.
    memo: Mutex<HashMap<(PathBuf, String), MemoEntry>>,
}

impl AppState {
    pub fn new(cfg: Config, db: Db) -> Result<Arc<Self>> {
        crate::route::validate(&cfg)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(600))
            // The client decides about redirects; following them here could carry
            // its API key to another host.
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(90))
            .user_agent(concat!("ao-proxy/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Arc::new(Self {
            cfg: Arc::new(cfg),
            db,
            http,
            memo: Mutex::new(HashMap::new()),
        }))
    }

    /// Rendered once per conversation and then frozen, even if notes or the
    /// index change: the block sits before the message history, so changing it
    /// would make the provider re-bill that history as uncached input.
    fn memory_block(&self, root: &Path, conversation: &str) -> Option<String> {
        let key = (root.to_path_buf(), conversation.to_string());
        let lock = || self.memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((used, v)) = lock().get_mut(&key) {
            *used = Instant::now();
            return v.clone();
        }
        let v = ao_memory::render(&self.db, root, self.cfg.transform.memory_budget_tokens)
            .map_err(|e| tracing::warn!("memory render failed: {e:#}"))
            .ok()
            .flatten();
        let mut memo = lock();
        memo.retain(|_, (used, _)| used.elapsed() < MEMO_IDLE);
        // A concurrent request may have rendered first; everyone uses that one.
        memo.entry(key).or_insert((Instant::now(), v)).1.clone()
    }
}

pub fn router(st: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/ao/stats", get(stats))
        .route("/ao/blob/{id}", get(blob))
        .route("/ao/remember", post(remember))
        .route("/ao/impact", get(impact))
        .route("/ao/graph", get(graph))
        .fallback(proxy)
        .layer(axum::middleware::from_fn_with_state(st.clone(), guard))
        .with_state(st)
}

/// Lets the launcher tell this proxy from any other server on the port before it
/// sends credentials there.
pub const VERSION_HEADER: &str = "x-ao-version";

async fn healthz() -> impl IntoResponse {
    ([(VERSION_HEADER, env!("CARGO_PKG_VERSION"))], "ok")
}

/// Host name of `scheme://host:port/…` or `host:port`, lowercase, no brackets.
fn host_of(s: &str) -> String {
    let s = s.split_once("://").map_or(s, |(_, r)| r);
    let s = s.split('/').next().unwrap_or("");
    let host = match s.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => s.split(':').next().unwrap_or(""),
    };
    host.to_ascii_lowercase()
}

/// Web pages can reach loopback ports. Refuse requests a browser sends for another
/// site (`Origin`), and host names we do not go by, which is what a DNS-rebinding
/// page would send. IP addresses cannot be rebound.
fn is_trusted(cfg: &Config, host: Option<&str>, origin: Option<&str>) -> bool {
    let ip = |h: &str| h.parse::<std::net::IpAddr>().ok();
    let ours = |h: &str| h == "localhost" || h == host_of(&cfg.server.public_url);
    let host_ok = host
        .map(host_of)
        .is_none_or(|h| ours(&h) || ip(&h).is_some());
    let origin_ok = origin
        .map(host_of)
        .is_none_or(|h| ours(&h) || ip(&h).is_some_and(|i| i.is_loopback()));
    host_ok && origin_ok
}

async fn guard(
    State(st): State<Arc<AppState>>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let trusted = {
        // A header that is not valid text becomes "", which is never trusted.
        let get = |n: HeaderName| req.headers().get(n).map(|v| v.to_str().unwrap_or(""));
        is_trusted(&st.cfg, get(header::HOST), get(header::ORIGIN))
    };
    let other_user = req
        .extensions()
        .get::<ConnectInfo<Peer>>()
        .is_some_and(|c| c.0.other_user);
    if other_user && !st.cfg.server.allow_other_users {
        return error_response(
            StatusCode::FORBIDDEN,
            "refused: the client belongs to another user of this machine (server.allow_other_users)",
        );
    }
    if !trusted {
        return error_response(
            StatusCode::FORBIDDEN,
            "refused: unexpected Host or Origin header. If this is how your agent reaches the proxy, set server.public_url",
        );
    }
    next.run(req).await
}

pub async fn serve(cfg: Config, db: Db) -> Result<()> {
    let bind = cfg.server.bind.clone();
    let st = AppState::new(cfg, db)?;
    let purge_state = st.clone();
    tokio::spawn(async move {
        loop {
            let s = purge_state.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = ao_core::maintain(&s.db, &s.cfg) {
                    tracing::warn!("cleanup failed: {e:#}");
                }
            })
            .await;
            tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
        }
    });
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    tracing::info!(
        "ao proxy listening on http://{bind} (upstream {})",
        st.cfg.server.upstream
    );
    if std::env::var_os("AO_IN_CONTAINER").is_none()
        && !bind.starts_with("127.")
        && !bind.starts_with("localhost")
        && !bind.starts_with("[::1]")
    {
        tracing::warn!("bound to a non-loopback address: anyone who can reach it can use your API credentials passthrough and read /ao/* endpoints");
    }
    let app = router(st).into_make_service_with_connect_info::<Peer>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Resolve on Ctrl-C or (unix) SIGTERM, so `docker stop` exits promptly.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

// ------------------------------------------------------------ admin endpoints

async fn stats(State(st): State<Arc<AppState>>) -> Response {
    let day = ao_core::now_secs() - 86_400;
    let res = tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>(json!({
            "all_time": ledger::summary(&st.db, 0)?,
            "last_24h": ledger::summary(&st.db, day)?,
        }))
    })
    .await;
    match res {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "stats unavailable").into_response(),
    }
}

async fn blob(
    State(st): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if id.len() != 16 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, "bad id").into_response();
    }
    match blobs::get(&st.db, &id) {
        Ok(Some(text)) => {
            let text = match q.get("lines").map(|r| line_range(&text, r)) {
                Some(Ok(t)) => t,
                Some(Err(e)) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
                None => text,
            };
            let body = match q.get("grep") {
                Some(p) => grep_text(&text, p),
                None => text,
            };
            ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            "no such blob (expired or never stored)",
        )
            .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "store error").into_response(),
    }
}

/// Lines `A-B` (1-based, inclusive), `A-` to the end, or the single line `A`.
pub fn line_range(text: &str, range: &str) -> Result<String> {
    let parse = |s: &str| s.trim().parse::<usize>().ok().filter(|n| *n > 0);
    let (from, to) = match range.split_once('-') {
        Some((a, "")) => (parse(a), Some(usize::MAX)),
        Some((a, b)) => (parse(a), parse(b)),
        None => (parse(range), parse(range)),
    };
    let (Some(from), Some(to)) = (from, to) else {
        anyhow::bail!("bad line range '{range}': use A-B, A- or A (first line is 1)");
    };
    anyhow::ensure!(from <= to, "bad line range '{range}': start is after end");
    Ok(text
        .split('\n')
        .skip(from - 1)
        .take((to - from).saturating_add(1))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Case-insensitive regex (or literal fallback) line filter, capped at 500 lines.
pub fn grep_text(text: &str, pattern: &str) -> String {
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .or_else(|_| {
            regex::RegexBuilder::new(&regex::escape(pattern))
                .case_insensitive(true)
                .build()
        });
    let Ok(re) = re else { return String::new() };
    text.lines()
        .filter(|l| re.is_match(l))
        .take(500)
        .collect::<Vec<_>>()
        .join("\n")
}

async fn graph_query(
    st: Arc<AppState>,
    q: HashMap<String, String>,
    f: fn(&Db, &str, &HashMap<String, String>) -> anyhow::Result<String>,
) -> Response {
    let Some(project) = q.get("project").cloned() else {
        return (StatusCode::BAD_REQUEST, "need ?project=<absolute path>").into_response();
    };
    let res = tokio::task::spawn_blocking(move || {
        let root = ao_core::paths::project_root(Path::new(&project));
        f(&st.db, &root.to_string_lossy(), &q)
    })
    .await;
    match res {
        Ok(Ok(t)) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], t).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response(),
    }
}

async fn impact(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    graph_query(st, q, |db, project, q| {
        let file = q
            .get("file")
            .ok_or_else(|| anyhow::anyhow!("need ?file=<path relative to project>"))?;
        let hits = ao_memory::graph::impact(db, project, file, 4)?;
        Ok(hits
            .iter()
            .map(|(p, d)| format!("{p}  (distance {d})"))
            .collect::<Vec<_>>()
            .join("\n"))
    })
    .await
}

async fn graph(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    graph_query(st, q, |db, project, _| {
        ao_memory::graph::mermaid(db, project, 60)
    })
    .await
}

async fn remember(State(st): State<Arc<AppState>>, axum::Json(v): axum::Json<Value>) -> Response {
    let (Some(project), Some(text)) = (
        v.get("project").and_then(Value::as_str),
        v.get("text").and_then(Value::as_str),
    ) else {
        return (StatusCode::BAD_REQUEST, "need project and text").into_response();
    };
    let file = v.get("file").and_then(Value::as_str).map(str::to_string);
    let (project, text) = (project.to_string(), text.to_string());
    let res = tokio::task::spawn_blocking(move || {
        let root = ao_core::paths::project_root(Path::new(&project));
        ao_memory::remember(&st.db, &root, &text, file.as_deref())
    })
    .await;
    match res {
        Ok(Ok(id)) => axum::Json(json!({"id": id})).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response(),
    }
}

// ------------------------------------------------------------------ the proxy

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    let body =
        json!({"type":"error","error":{"type":"api_error","message":format!("ao proxy: {msg}")}});
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

struct Target {
    url: String,
    /// Credentials replacing the client's. `None` = forward the client's own.
    auth: Option<(HeaderName, HeaderValue)>,
    provider: String,
}

/// Path prefix under which the OpenAI formats are served: `<proxy>/openai/v1` is
/// the base URL to give an agent.
pub const OPENAI_PREFIX: &str = "/openai/v1";

/// The same for the Gemini format: `<proxy>/gemini`.
pub const GEMINI_PREFIX: &str = "/gemini";

/// Which API a request path belongs to, with the rest of the path.
#[derive(Clone, Copy)]
enum Api<'a> {
    Anthropic,
    OpenAi(&'a str),
    Gemini(&'a str),
}

impl<'a> Api<'a> {
    fn of(path_q: &'a str) -> Self {
        let under = |prefix: &str| {
            path_q
                .strip_prefix(prefix)
                .filter(|r| r.is_empty() || r.starts_with(['/', '?']))
        };
        match (under(OPENAI_PREFIX), under(GEMINI_PREFIX)) {
            (Some(rest), _) => Self::OpenAi(rest),
            (_, Some(rest)) => Self::Gemini(rest),
            _ => Self::Anthropic,
        }
    }

    /// Is this a request that generates a reply (the only kind we rewrite)?
    fn generates(self, path: &str) -> bool {
        match self {
            Self::Anthropic => path.ends_with("/v1/messages"),
            Self::OpenAi(rest) => matches!(
                rest.split('?').next(),
                Some("/responses" | "/chat/completions")
            ),
            Self::Gemini(rest) => gemini::model_of(rest).is_some(),
        }
    }
}

/// A ChatGPT sign-in only works on ChatGPT's own backend, and its token must not
/// be sent to whichever `openai_upstream` is configured.
fn openai_target(cfg: &Config, headers: &HeaderMap, rest: &str) -> Target {
    let base = if headers.contains_key("chatgpt-account-id") {
        &cfg.server.chatgpt_upstream
    } else {
        &cfg.server.openai_upstream
    };
    Target {
        url: format!("{}{rest}", base.trim_end_matches('/')),
        auth: None,
        provider: "openai".into(),
    }
}

/// Codex compresses request bodies when signed in with ChatGPT.
fn unzstd(body: &[u8], max: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(body)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .take(max as u64 + 1)
        .read_to_end(&mut out)?;
    anyhow::ensure!(out.len() <= max, "decompressed body too large");
    Ok(out)
}

fn resolve_target(cfg: &Config, t: Option<&Transformed>, path_q: &str) -> Result<Target, String> {
    if let Some(d) = t.and_then(|t| t.route.as_ref()) {
        if d.provider != "anthropic" {
            let p = cfg.providers.get(&d.provider).ok_or("unknown provider")?;
            let key = std::env::var(&p.api_key_env).map_err(|_| {
                format!(
                    "env var {} for provider '{}' is not set",
                    p.api_key_env, d.provider
                )
            })?;
            let (name, value) = if p.auth == "x-api-key" {
                ("x-api-key".to_string(), key)
            } else {
                ("authorization".to_string(), format!("Bearer {key}"))
            };
            return Ok(Target {
                url: format!("{}{}", p.base_url.trim_end_matches('/'), path_q),
                auth: Some((
                    HeaderName::from_bytes(name.as_bytes()).map_err(|e| e.to_string())?,
                    HeaderValue::from_str(&value).map_err(|_| "api key has invalid characters")?,
                )),
                provider: d.provider.clone(),
            });
        }
    }
    Ok(Target {
        url: format!("{}{}", cfg.server.upstream.trim_end_matches('/'), path_q),
        auth: None,
        provider: "anthropic".into(),
    })
}

struct Finalizer {
    st: Arc<AppState>,
    tap: Option<UsageTap>,
    rec: ledger::RequestRecord,
}

impl Drop for Finalizer {
    fn drop(&mut self) {
        let Some(tap) = self.tap.take() else { return };
        let usage = tap.finish();
        let rec = &mut self.rec;
        rec.usage = usage;
        if !(200..300).contains(&rec.status) {
            // Not billed, and the client will retry: counting it would double up.
            (rec.saved_est, rec.saved_new, rec.added_est) = (0, 0, 0);
        }
        rec.edits_saved_usd = pricing::edits_saved(
            &self.st.cfg,
            &rec.model_out,
            usage,
            rec.saved_new,
            rec.saved_est.saturating_sub(rec.saved_new),
            rec.added_est,
        );
        rec.cost_usd = pricing::cost(&self.st.cfg, &rec.model_out, usage);
        rec.baseline_usd = if rec.routed {
            pricing::cost(&self.st.cfg, &rec.model_in, usage)
        } else {
            None
        };
        if let Err(e) = ledger::record_request(&self.st.db, rec) {
            tracing::warn!("ledger write failed: {e:#}");
        }
    }
}

async fn proxy(State(st): State<Arc<AppState>>, req: Request) -> Response {
    let (mut parts, body) = req.into_parts();
    let max = st.cfg.server.max_body_mb * 1024 * 1024;
    let mut bytes = match axum::body::to_bytes(body, max).await {
        Ok(b) => b,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    let path_q = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let api = Api::of(&path_q);
    if matches!(api, Api::OpenAi(_)) && parts.headers.contains_key(header::UPGRADE) {
        // Codex tries a WebSocket first and falls back to HTTP on this status.
        return error_response(StatusCode::UPGRADE_REQUIRED, "WebSocket is not supported");
    }
    let is_messages = parts.method == Method::POST && api.generates(parts.uri.path());
    let bypass = parts.headers.contains_key("x-ao-bypass");

    if is_messages
        && !bypass
        && parts
            .headers
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v == "zstd")
    {
        match unzstd(&bytes, max) {
            Ok(plain) => {
                bytes = plain.into();
                parts.headers.remove(header::CONTENT_ENCODING);
            }
            Err(e) => tracing::warn!("body not decompressed (forwarding unmodified): {e:#}"),
        }
    }

    let mut out_body = bytes.clone();
    let mut transformed: Option<Transformed> = None;
    if is_messages && !bypass {
        let s2 = st.clone();
        let input = bytes.clone();
        let path_q = path_q.clone();
        let res = tokio::task::spawn_blocking(move || {
            let mem = |root: &Path, conv: &str| s2.memory_block(root, conv);
            let ctx = Ctx {
                cfg: &s2.cfg,
                db: &s2.db,
                memory: &mem,
            };
            match Api::of(&path_q) {
                Api::Anthropic => transform::run(&ctx, &input),
                Api::OpenAi(_) => openai::run(&ctx, &input),
                Api::Gemini(rest) => {
                    gemini::run(&ctx, &input, gemini::model_of(rest).unwrap_or(""))
                }
            }
        })
        .await;
        match res {
            Ok(Ok(t)) => {
                out_body = t.body.clone().into();
                transformed = Some(t);
            }
            Ok(Err(e)) => tracing::warn!("transform skipped (forwarding unmodified): {e:#}"),
            Err(e) => tracing::warn!("transform task failed (forwarding unmodified): {e}"),
        }
    }

    // Debugging aid, off by default: writes forwarded bodies (which contain your
    // prompts!) to $AO_DUMP_DIR so cache-prefix changes can be diffed.
    if let (true, Some(dir)) = (is_messages, std::env::var_os("AO_DUMP_DIR")) {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = PathBuf::from(dir);
        let _ = std::fs::write(dir.join(format!("req{n}.in.json")), &bytes);
        let _ = std::fs::write(dir.join(format!("req{n}.out.json")), &out_body);
    }

    let target = match api {
        Api::OpenAi(rest) => openai_target(&st.cfg, &parts.headers, rest),
        Api::Gemini(rest) => Target {
            url: format!(
                "{}{rest}",
                st.cfg.server.gemini_upstream.trim_end_matches('/')
            ),
            auth: None,
            provider: "gemini".into(),
        },
        Api::Anthropic => match resolve_target(&st.cfg, transformed.as_ref(), &path_q) {
            Ok(t) => t,
            Err(m) => return error_response(StatusCode::BAD_GATEWAY, &m),
        },
    };

    let mut headers = HeaderMap::new();
    for (k, v) in parts.headers.iter() {
        if is_hop_by_hop(k) || k == header::ACCEPT_ENCODING || k.as_str() == "x-ao-bypass" {
            continue;
        }
        if target.auth.is_some() && matches!(k.as_str(), "x-api-key" | "authorization" | "cookie") {
            continue; // never leak the client's Anthropic credentials to another provider
        }
        headers.append(k.clone(), v.clone());
    }
    if let Some((k, v)) = &target.auth {
        headers.insert(k.clone(), v.clone());
    }

    let upstream = st
        .http
        .request(parts.method.clone(), &target.url)
        .headers(headers)
        .body(out_body)
        .send()
        .await;
    let resp = match upstream {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("upstream error: {e}");
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("upstream unreachable: {e}"),
            );
        }
    };

    let status = resp.status();
    let mut out_headers = HeaderMap::new();
    for (k, v) in resp.headers().iter() {
        if !is_hop_by_hop(k) || k == header::CONTENT_LENGTH {
            out_headers.append(k.clone(), v.clone());
        }
    }
    let is_sse = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));

    let body = if let (true, Some(t)) = (is_messages, transformed.as_ref()) {
        let mut fin = Finalizer {
            st: st.clone(),
            tap: Some(UsageTap::new(is_sse)),
            rec: ledger::RequestRecord {
                project: t.project.as_ref().map(|p| p.to_string_lossy().into_owned()),
                model_in: t.model_in.clone(),
                model_out: t.model_out.clone(),
                provider: target.provider.clone(),
                status: status.as_u16(),
                saved_est: t.saved_est,
                saved_new: t.saved_new,
                added_est: t.added_est,
                routed: t.route.is_some(),
                stream: t.stream,
                ..Default::default()
            },
        };
        let stream = resp.bytes_stream().map(move |chunk| {
            if let (Ok(b), Some(tap)) = (&chunk, fin.tap.as_mut()) {
                tap.feed(b);
            }
            chunk
        });
        Body::from_stream(stream)
    } else {
        Body::from_stream(resp.bytes_stream())
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = out_headers;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_hosts_and_origins_are_trusted() {
        let mut cfg = Config::default();
        let ok = |c: &Config, h: Option<&str>, o: Option<&str>| is_trusted(c, h, o);
        for h in [
            "127.0.0.1:8787",
            "localhost:1",
            "[::1]:8787",
            "172.17.0.2:8787",
        ] {
            assert!(ok(&cfg, Some(h), None), "{h}");
        }
        assert!(ok(&cfg, None, None));
        assert!(ok(&cfg, Some("127.0.0.1"), Some("http://localhost:3000")));
        for h in ["evil.example:8787", "127.0.0.1.evil.example", ""] {
            assert!(!ok(&cfg, Some(h), None), "{h}");
        }
        for o in ["https://evil.example", "null", "http://10.0.0.5"] {
            assert!(!ok(&cfg, Some("127.0.0.1:8787"), Some(o)), "{o}");
        }
        assert!(!ok(&cfg, Some("ao:8787"), None));
        cfg.server.public_url = "http://ao:8787".into();
        assert!(ok(&cfg, Some("ao:8787"), None));
    }

    #[test]
    fn line_ranges() {
        let t = "a\nb\nc\nd";
        assert_eq!(line_range(t, "2-3").unwrap(), "b\nc");
        assert_eq!(line_range(t, "3-").unwrap(), "c\nd");
        assert_eq!(line_range(t, "4").unwrap(), "d");
        assert_eq!(line_range(t, "9-12").unwrap(), "");
        for bad in ["0-2", "3-2", "x", "", "-3"] {
            assert!(line_range(t, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn grep_filters_and_falls_back_to_literal() {
        let t = "alpha\nBeta error\ngamma (x";
        assert_eq!(grep_text(t, "error"), "Beta error");
        assert_eq!(grep_text(t, "(x"), "gamma (x");
    }
}
