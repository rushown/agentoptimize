use ao_core::{db, ledger, Config};
use ao_proxy::{router, AppState};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{any, post};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Seen = (String, HeaderMap, Vec<u8>);

#[derive(Clone, Default)]
struct Mock {
    seen: Arc<Mutex<Vec<Seen>>>,
}

const SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":21,\"cache_read_input_tokens\":1000,\"cache_creation_input_tokens\":40,\"output_tokens\":1}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hi\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":55}}\n\n";

async fn mock_handler(
    State(m): State<Mock>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    m.seen
        .lock()
        .unwrap()
        .push((uri.path().to_string(), headers, body.to_vec()));
    let streaming = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v["stream"].as_bool())
        .unwrap_or(false);
    if streaming {
        ([("content-type", "text/event-stream")], SSE.to_string()).into_response()
    } else {
        (
            [("content-type", "application/json")],
            json!({"usage":{"input_tokens":5,"output_tokens":6}}).to_string(),
        )
            .into_response()
    }
}

async fn spawn_mock() -> (String, Mock) {
    let m = Mock::default();
    let app = axum::Router::new()
        .route("/v1/messages", post(mock_handler))
        .fallback(any(mock_handler))
        .with_state(m.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), m)
}

async fn spawn_proxy(cfg: Config) -> (String, Arc<AppState>) {
    let db = db::open_at(std::path::Path::new(":memory:")).unwrap();
    let st = AppState::new(cfg, db).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = router(st.clone());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), st)
}

fn big_request(model: &str, stream: bool) -> Value {
    let log: String = (0..4000)
        .map(|i| format!("log line {i} with some content"))
        .collect::<Vec<_>>()
        .join("\n");
    json!({
        "model": model, "stream": stream, "max_tokens": 100,
        "system": "You are a helper.", "tools": [{"name":"Bash"}],
        "messages": [
            {"role":"user","content":"run tests"},
            {"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"make"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":log}]}
        ]
    })
}

async fn wait_for_requests(st: &Arc<AppState>, n: u64) -> ledger::Summary {
    for _ in 0..50 {
        let s = ledger::summary(&st.db, 0).unwrap();
        if s.requests >= n {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ledger::summary(&st.db, 0).unwrap()
}

#[tokio::test]
async fn streams_unchanged_compresses_request_and_records_usage() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    cfg.pricing.insert(
        "sonnet".into(),
        ao_core::config::Price {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        },
    );
    let (px, st) = spawn_proxy(cfg).await;

    let req = big_request("claude-sonnet-5-5", true);
    let original_len = serde_json::to_vec(&req).unwrap().len();
    let resp = reqwest::Client::new()
        .post(format!("{px}/v1/messages?beta=true"))
        .header("x-api-key", "sk-client-key")
        .header("anthropic-version", "2023-06-01")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    assert_eq!(
        resp.text().await.unwrap(),
        SSE,
        "SSE bytes pass through untouched"
    );

    let seen = mock.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let (path, headers, body) = &seen[0];
    assert_eq!(path, "/v1/messages");
    assert_eq!(
        headers["x-api-key"], "sk-client-key",
        "client creds forwarded to Anthropic"
    );
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(
        body.len() < original_len / 10,
        "request shrank: {} -> {}",
        original_len,
        body.len()
    );
    let sent: Value = serde_json::from_slice(body).unwrap();
    assert!(sent["system"].to_string().contains("<ao-guidelines>"));
    let tr = sent["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap();
    assert!(tr.contains("log line 0 ") && tr.contains("log line 3999") && tr.contains("[ao:"));

    let s = wait_for_requests(&st, 1).await;
    assert_eq!(s.requests, 1);
    assert_eq!(
        (
            s.input_tokens,
            s.output_tokens,
            s.cache_read_tokens,
            s.cache_write_tokens
        ),
        (21, 55, 1000, 40)
    );
    assert!(s.tool_result_saved_tokens_est > 5000);
    let expected = (21.0 * 3.0 + 55.0 * 15.0 + 1000.0 * 0.3 + 40.0 * 3.75) / 1e6;
    assert!((s.cost_usd.unwrap() - expected).abs() < 1e-12);
}

#[tokio::test]
async fn blob_endpoint_returns_the_omitted_original() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    let (px, _st) = spawn_proxy(cfg).await;
    let c = reqwest::Client::new();
    c.post(format!("{px}/v1/messages"))
        .json(&big_request("m", false))
        .send()
        .await
        .unwrap();
    let body = mock.seen.lock().unwrap()[0].2.clone();
    let sent: Value = serde_json::from_slice(&body).unwrap();
    let tr = sent["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    let id = tr
        .split("ao show ")
        .nth(1)
        .unwrap()
        .split('`')
        .next()
        .unwrap()
        .to_string();

    let full = c
        .get(format!("{px}/ao/blob/{id}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(full.contains("log line 2000 with") && full.lines().count() == 4000);
    let grep = c
        .get(format!("{px}/ao/blob/{id}?grep=line%203999"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(grep, "log line 3999 with some content");
    assert_eq!(
        c.get(format!("{px}/ao/blob/0000000000000000"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        c.get(format!("{px}/ao/blob/..%2f..%2fetc"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
}

/// The memory block precedes the history, so it must not change during a
/// conversation, whatever happens to the project meanwhile.
#[tokio::test]
async fn memory_is_frozen_per_conversation_and_found_in_messages() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    let (px, st) = spawn_proxy(cfg).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();
    ao_memory::index_project(&st.db, &root, 100, 512).unwrap();
    ao_memory::remember(&st.db, &root, "alpha is pure", Some("a.rs")).unwrap();

    let c = reqwest::Client::new();
    let send = |session: &str, turns: usize| {
        let mut msgs = vec![json!({"role":"user","content":
            format!(" - Primary working directory: {}\n", root.display())})];
        for i in 0..turns {
            msgs.push(json!({"role":"assistant","content":format!("a{i}")}));
            msgs.push(json!({"role":"user","content":format!("u{i}")}));
        }
        c.post(format!("{px}/v1/messages"))
            .json(&json!({"model":"m","metadata":{"user_id":session},
                "tools":[{"name":"Bash"}],"messages":msgs}))
            .send()
    };
    send("s1", 0).await.unwrap();
    // Edit the file (note goes stale), reindex and add a note.
    std::fs::write(root.join("a.rs"), "pub fn alpha() {}\npub fn beta() {}\n").unwrap();
    ao_memory::index_project(&st.db, &root, 100, 512).unwrap();
    ao_memory::remember(&st.db, &root, "beta is new", Some("a.rs")).unwrap();
    send("s1", 1).await.unwrap();
    send("s2", 0).await.unwrap();

    let sys: Vec<String> = mock
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, b)| {
            let mut v: Value = serde_json::from_slice(b).unwrap();
            v["system"].take().to_string()
        })
        .collect();
    assert!(sys[0].contains("<ao-memory>") && sys[0].contains("alpha is pure"));
    assert_eq!(sys[0], sys[1], "same conversation: byte-identical system");
    assert!(
        sys[2].contains("beta is new"),
        "new conversation: fresh memory"
    );
    assert!(sys[2].contains("UNVERIFIED notes"));
}

#[tokio::test]
async fn redirects_are_returned_not_followed() {
    let (other, m) = spawn_mock().await;
    let to = format!("{other}/v1/messages");
    let app = axum::Router::new().fallback(any(move || async move {
        (StatusCode::TEMPORARY_REDIRECT, [("location", to)])
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = Config::default();
    cfg.server.upstream = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let (px, _st) = spawn_proxy(cfg).await;
    let c = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = c
        .post(format!("{px}/v1/messages"))
        .header("x-api-key", "sk-client")
        .json(&big_request("m", false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 307);
    assert!(
        m.seen.lock().unwrap().is_empty(),
        "key sent to another host"
    );
}

#[tokio::test]
async fn browser_pages_are_refused_and_nothing_is_forwarded() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    let (px, _st) = spawn_proxy(cfg).await;
    let c = reqwest::Client::new();
    for (k, v) in [("origin", "https://evil.example"), ("host", "evil.example")] {
        for path in ["/v1/messages", "/ao/stats"] {
            let r = c
                .post(format!("{px}{path}"))
                .header(k, v)
                .json(&big_request("m", false))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403, "{k} {path}");
        }
    }
    assert!(mock.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn client_json_key_order_is_preserved() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    let (px, _st) = spawn_proxy(cfg).await;
    let raw = r#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"X","input":{"zeta":1,"alpha":2}}]}]}"#;
    reqwest::Client::new()
        .post(format!("{px}/v1/messages"))
        .body(raw)
        .send()
        .await
        .unwrap();
    let sent = String::from_utf8(mock.seen.lock().unwrap()[0].2.clone()).unwrap();
    assert!(sent.contains(r#"{"zeta":1,"alpha":2}"#), "{sent}");
    assert!(sent.starts_with(r#"{"model":"m","messages""#), "{sent}");
}

#[tokio::test]
async fn bypass_header_and_other_paths_are_untouched() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    let (px, _st) = spawn_proxy(cfg).await;
    let c = reqwest::Client::new();
    let raw = serde_json::to_vec(&big_request("m", false)).unwrap();
    c.post(format!("{px}/v1/messages"))
        .header("x-ao-bypass", "1")
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    c.get(format!("{px}/v1/models")).send().await.unwrap();
    let seen = mock.seen.lock().unwrap().clone();
    assert_eq!(seen[0].2, raw, "bypass forwards exact bytes");
    assert!(!seen[0].1.contains_key("x-ao-bypass"));
    assert_eq!(seen[1].0, "/v1/models");
    assert_eq!(
        c.get(format!("{px}/healthz"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn routes_to_other_provider_without_leaking_client_credentials() {
    let (anthropic, m_anthropic) = spawn_mock().await;
    let (deepseek, m_deepseek) = spawn_mock().await;
    std::env::set_var("AO_TEST_DS_KEY", "ds-secret");
    let cfg: Config = toml::from_str(&format!(
        r#"
[server]
upstream = "{anthropic}"
[providers.deepseek]
base_url = "{deepseek}/anthropic"
api_key_env = "AO_TEST_DS_KEY"
[pricing."haiku"]
input = 1.0
output = 5.0
[pricing."flash"]
input = 0.1
output = 0.2
[[routes]]
name = "cheap-background"
provider = "deepseek"
model = "deepseek-v4-flash"
[routes.when]
model = "claude-haiku*"
has_tools = false
"#
    ))
    .unwrap();
    cfg.validate().unwrap();
    let (px, st) = spawn_proxy(cfg).await;
    let c = reqwest::Client::new();
    let body = json!({"model":"claude-haiku-5-5","max_tokens":10,"messages":[{"role":"user","content":"title this"}]});
    let r = c
        .post(format!("{px}/v1/messages"))
        .header("x-api-key", "sk-client-SECRET")
        .header("authorization", "Bearer client-oauth-SECRET")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    assert!(m_anthropic.seen.lock().unwrap().is_empty());
    let seen = m_deepseek.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/anthropic/v1/messages");
    assert_eq!(seen[0].1["authorization"], "Bearer ds-secret");
    assert!(!seen[0].1.contains_key("x-api-key"));
    let dump = format!("{:?}", seen[0].1);
    assert!(
        !dump.contains("SECRET"),
        "client credentials must not reach another provider"
    );
    let sent: Value = serde_json::from_slice(&seen[0].2).unwrap();
    assert_eq!(sent["model"], "deepseek-v4-flash");

    let s = wait_for_requests(&st, 1).await;
    assert_eq!(s.routed_requests, 1);
    assert!(s.routing_saved_usd.unwrap() > 0.0);

    // A request that does not match stays on Anthropic with the client's key.
    let sonnet = json!({"model":"claude-sonnet-5-5","max_tokens":10,"messages":[{"role":"user","content":"x"}]});
    c.post(format!("{px}/v1/messages"))
        .header("x-api-key", "sk-client")
        .json(&sonnet)
        .send()
        .await
        .unwrap();
    assert_eq!(
        m_anthropic.seen.lock().unwrap()[0].1["x-api-key"],
        "sk-client"
    );
}

#[tokio::test]
async fn missing_provider_key_is_a_clear_502_not_a_leak() {
    let (anthropic, m) = spawn_mock().await;
    let cfg: Config = toml::from_str(&format!(
        r#"
[server]
upstream = "{anthropic}"
[providers.p]
base_url = "http://127.0.0.1:1"
api_key_env = "AO_TEST_DEFINITELY_UNSET"
[[routes]]
name = "all"
provider = "p"
"#
    ))
    .unwrap();
    let (px, _st) = spawn_proxy(cfg).await;
    let r = reqwest::Client::new()
        .post(format!("{px}/v1/messages"))
        .header("x-api-key", "sk-client")
        .json(&json!({"model":"m","messages":[{"role":"user","content":"x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let v: Value = r.json().await.unwrap();
    assert!(v["error"]["message"]
        .as_str()
        .unwrap()
        .contains("AO_TEST_DEFINITELY_UNSET"));
    assert!(m.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unreachable_upstream_and_malformed_body_fail_gracefully() {
    let mut cfg = Config::default();
    cfg.server.upstream = "http://127.0.0.1:1".into();
    let (px, _st) = spawn_proxy(cfg).await;
    let r = reqwest::Client::new()
        .post(format!("{px}/v1/messages"))
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(r.json::<Value>().await.unwrap()["type"], "error");
}

#[tokio::test]
async fn malformed_body_is_forwarded_unmodified() {
    let (up, mock) = spawn_mock().await;
    let mut cfg = Config::default();
    cfg.server.upstream = up;
    let (px, _st) = spawn_proxy(cfg).await;
    reqwest::Client::new()
        .post(format!("{px}/v1/messages"))
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(mock.seen.lock().unwrap()[0].2, b"{not json");
}
