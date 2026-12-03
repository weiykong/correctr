use futures_util::StreamExt;
use reqwest::{Client, Request, Response, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::sleep;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    OpenAi,    // /chat/completions
    Anthropic, // /messages
    Gemini,    // :generateContent
    /// Native `/api/generate`. Resolvers use the OpenAI protocol for Ollama,
    /// so nothing constructs this today; the streamer stays for that wire format.
    #[allow(dead_code)]
    Ollama,
}

pub struct ProviderDef {
    pub id: &'static str,
    pub name: &'static str,
    pub kind: Kind,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub known_models: &'static [&'static str],
    pub env_keys: &'static [&'static str],
    pub key_url: &'static str,
    pub requires_key: bool,
}

pub static PROVIDERS: &[ProviderDef] = &[
    ProviderDef {
        id: "openai",
        name: "OpenAI",
        kind: Kind::OpenAi,
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        known_models: &["gpt-4o-mini", "gpt-4o", "o4-mini"],
        env_keys: &["OPENAI_API_KEY"],
        key_url: "https://platform.openai.com/api-keys",
        requires_key: true,
    },
    ProviderDef {
        id: "gemini",
        name: "Gemini",
        kind: Kind::Gemini,
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        default_model: "gemini-2.0-flash",
        known_models: &[
            "gemini-2.0-flash",
            "gemini-2.0-flash-lite",
            "gemini-1.5-pro",
            "gemini-2.5-flash",
        ],
        env_keys: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        key_url: "https://aistudio.google.com/apikey",
        requires_key: true,
    },
    ProviderDef {
        id: "anthropic",
        name: "Anthropic",
        kind: Kind::Anthropic,
        base_url: "https://api.anthropic.com/v1",
        default_model: "claude-sonnet-4-5",
        known_models: &[
            "claude-sonnet-4-5",
            "claude-haiku-4-5",
            "claude-opus-4-1",
        ],
        env_keys: &["ANTHROPIC_API_KEY"],
        key_url: "https://console.anthropic.com/settings/keys",
        requires_key: true,
    },
];

pub fn find_provider(id: &str) -> Option<&'static ProviderDef> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// Resolved provider: preset or custom (custom = OpenAI-compatible).
pub struct Resolved {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: Option<f32>,
    /// Preset providers require a key. Custom OpenAI-compatible endpoints do
    /// not, so a local server can be used without one.
    pub requires_key: bool,
}

pub fn strip_think_blocks(text: &str) -> String {
    // Remove  reasoning blocks (may be unclosed while streaming).
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        match rest[start..].find("</think>") {
            Some(end) => rest = &rest[start + end + "</think>".len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

pub fn client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // Each read resets this, so a stream can run longer than 90s as long as
        // tokens keep arriving. The total timeout is the hard cap.
        .read_timeout(Duration::from_secs(90))
        .timeout(Duration::from_secs(600))
        .build()
        .unwrap_or_default()
}

pub fn http_error(provider: &str, status: u16, body: &str) -> String {
    let msg = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            let msg = v
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(|m| m.as_str())
                        .map(String::from)
                        .or_else(|| e.as_str().map(String::from))
                })
                .or_else(|| v.get("message").and_then(|m| m.as_str()).map(String::from));
            msg
        })
        .unwrap_or_else(|| body.chars().take(200).collect());
    if msg.is_empty() {
        format!("{provider} HTTP {status}")
    } else {
        format!("{provider} HTTP {status}: {msg}")
    }
}

const MAX_ATTEMPTS: usize = 3;
const MAX_BACKOFF_SECS: u64 = 30;

fn retryable_status(status: StatusCode) -> bool {
    status.as_u16() == 429 || status.is_server_error()
}

fn parse_retry_after(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().map(|s| s.min(MAX_BACKOFF_SECS))
}

fn retryable_transport(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout()
}

fn transport_err(name: &str, err: &reqwest::Error) -> String {
    if err.is_timeout() {
        format!("{name} timed out before responding. Check your network and try again.")
    } else if err.is_connect() {
        format!("{name} could not be reached. Check the endpoint and your network.")
    } else {
        format!("{name} request failed: {err}")
    }
}

fn stream_err(name: &str, err: &reqwest::Error) -> String {
    if err.is_timeout() {
        format!("{name} stopped responding (timed out). Check your network and try again.")
    } else if err.is_connect() {
        format!("{name} connection dropped. Check your network and try again.")
    } else {
        format!("{name} stream interrupted: {err}")
    }
}

/// `None` when the provider does not require a key, or one is set.
pub fn missing_key_error(resolved: &Resolved) -> Option<String> {
    if resolved.requires_key && resolved.api_key.trim().is_empty() {
        Some(format!(
            "Set an API key for {} in Settings (or its env var)",
            resolved.name
        ))
    } else {
        None
    }
}

/// Percent-encode a single URL path segment. Model ids occasionally contain
/// characters (`/`, `:`, spaces) that would otherwise break the Gemini URL.
fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Pull complete lines out of `buf`, leaving a trailing partial line in place.
fn drain_lines(buf: &mut String) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = buf.find('\n') {
        let line = buf[..pos].trim().to_string();
        buf.replace_range(..pos + 1, "");
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

fn flush_tail(buf: &mut String) -> Option<String> {
    let line = buf.trim().to_string();
    buf.clear();
    if line.is_empty() {
        None
    } else {
        Some(line)
    }
}

#[derive(Debug)]
enum DataLine {
    Ignore,
    Done,
    Json(Value),
}

fn parse_data_line(line: &str) -> DataLine {
    let Some(rest) = line.trim().strip_prefix("data:") else {
        return DataLine::Ignore;
    };
    let data = rest.trim();
    if data.is_empty() {
        return DataLine::Ignore;
    }
    if data == "[DONE]" {
        return DataLine::Done;
    }
    match serde_json::from_str(data) {
        Ok(value) => DataLine::Json(value),
        Err(_) => DataLine::Ignore,
    }
}

/// Provider error object embedded in a 200 SSE/JSON line. `error: null` is not an error.
fn value_error(value: &Value) -> Option<String> {
    let err = value.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(text) = err.as_str() {
        let text = text.trim();
        return if text.is_empty() { None } else { Some(text.to_string()) };
    }
    let message = err.get("message").and_then(|m| m.as_str()).unwrap_or("").trim();
    if message.is_empty() {
        Some("the provider returned an error".to_string())
    } else {
        Some(message.to_string())
    }
}

fn append_delta(full: &mut String, delta: &str, on_chunk: &mut impl FnMut(&str)) {
    if delta.is_empty() {
        return;
    }
    full.push_str(delta);
    on_chunk(delta);
}

async fn read_http_error(name: &str, status: StatusCode, resp: Response) -> String {
    match resp.text().await {
        Ok(text) => http_error(name, status.as_u16(), &text),
        Err(err) => format!(
            "{name} HTTP {}: could not read the error response ({err})",
            status.as_u16()
        ),
    }
}

/// `on_line` returns Ok(true) to stop early (a normal `[DONE]`).
async fn for_each_line<F>(resp: Response, name: &str, mut on_line: F) -> Result<(), String>
where
    F: FnMut(&str) -> Result<bool, String>,
{
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|err| stream_err(name, &err))?;
        buf.push_str(&String::from_utf8_lossy(&chunk));
        for line in drain_lines(&mut buf) {
            if on_line(&line)? {
                return Ok(());
            }
        }
    }
    if let Some(line) = flush_tail(&mut buf) {
        let _ = on_line(&line)?;
    }
    Ok(())
}

/// Send with backoff on 429/5xx and connect errors, honoring the `Retry-After`
/// seconds form. Returns the final response; the caller formats the error from
/// its body. Only a non-retryable status or the last attempt exits early.
async fn send_with_retry(http: &Client, req: &Request, name: &str) -> Result<Response, String> {
    let mut delay = 1u64;
    for attempt in 1..=MAX_ATTEMPTS {
        let cloned = match req.try_clone() {
            Some(c) => c,
            None => return Err(format!("{name}: cannot clone request")),
        };
        match http.execute(cloned).await {
            Ok(resp) => {
                if !retryable_status(resp.status()) || attempt == MAX_ATTEMPTS {
                    return Ok(resp);
                }
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after)
                    .unwrap_or(delay);
                log::warn!(
                    "{name} HTTP {} — retry in {wait}s (attempt {attempt}/{MAX_ATTEMPTS})",
                    resp.status().as_u16()
                );
                sleep(Duration::from_secs(wait)).await;
                delay = (delay * 2).min(MAX_BACKOFF_SECS);
            }
            Err(e) => {
                if attempt == MAX_ATTEMPTS || !retryable_transport(&e) {
                    return Err(transport_err(name, &e));
                }
                log::warn!(
                    "{name} network error — retry in {delay}s (attempt {attempt}/{MAX_ATTEMPTS}): {e}"
                );
                sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(MAX_BACKOFF_SECS);
            }
        }
    }
    Err(format!("{name}: retry loop exhausted"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_think_blocks_closed() {
        assert_eq!(strip_think_blocks("<think>plan
</think>

Result"), "Result");
    }

    #[test]
    fn strip_think_blocks_unclosed_drops_tail() {
        let streamed = "Result\n\n".to_owned() + "<think>" + "\nhalf-streamed";
        assert_eq!(strip_think_blocks(&streamed), "Result");
    }

    #[test]
    fn http_error_parses_openai_shape() {
        let e = http_error("openai", 429, r#"{"error":{"message":"rate limited"}}"#);
        assert_eq!(e, "openai HTTP 429: rate limited");
    }

    #[test]
    fn http_error_string_error_shape() {
        let e = http_error("anthropic", 401, r#"{"error":"invalid key"}"#);
        assert_eq!(e, "anthropic HTTP 401: invalid key");
    }

    #[test]
    fn http_error_non_json_body_truncates() {
        let e = http_error("gemini", 500, "Internal Server Error");
        assert_eq!(e, "gemini HTTP 500: Internal Server Error");
    }

    #[test]
    fn provider_lookup() {
        assert_eq!(find_provider("openai").map(|p| p.kind), Some(Kind::OpenAi));
        assert_eq!(find_provider("anthropic").map(|p| p.kind), Some(Kind::Anthropic));
        assert!(find_provider("ollama").is_none()); // not a preset; custom providers cover it
        assert!(find_provider("nope").is_none());
    }

    #[test]
    fn retryable_statuses() {
        assert!(retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(retryable_status(StatusCode::BAD_GATEWAY));
        assert!(!retryable_status(StatusCode::BAD_REQUEST));
        assert!(!retryable_status(StatusCode::UNAUTHORIZED));
        assert!(!retryable_status(StatusCode::OK));
    }

    #[test]
    fn missing_key_only_when_required_and_empty() {
        let mut resolved = Resolved {
            id: "openai".into(),
            name: "OpenAI".into(),
            kind: Kind::OpenAi,
            base_url: "https://api.openai.com/v1".into(),
            api_key: "  ".into(),
            model: "gpt-4o-mini".into(),
            temperature: None,
            requires_key: true,
        };
        assert!(missing_key_error(&resolved).unwrap().contains("OpenAI"));
        resolved.api_key = "sk-test".into();
        assert!(missing_key_error(&resolved).is_none());
        resolved.api_key.clear();
        resolved.requires_key = false;
        assert!(missing_key_error(&resolved).is_none());
    }

    #[test]
    fn value_error_reads_provider_shapes() {
        let openai: Value = serde_json::from_str(r#"{"error":{"message":"quota exceeded"}}"#).unwrap();
        assert_eq!(value_error(&openai).as_deref(), Some("quota exceeded"));
        let anthropic: Value =
            serde_json::from_str(r#"{"type":"error","error":{"type":"api_error","message":"overloaded"}}"#)
                .unwrap();
        assert_eq!(value_error(&anthropic).as_deref(), Some("overloaded"));
        let ollama: Value = serde_json::from_str(r#"{"error":"model not found"}"#).unwrap();
        assert_eq!(value_error(&ollama).as_deref(), Some("model not found"));
        let ok: Value = serde_json::from_str(r#"{"error":null,"choices":[]}"#).unwrap();
        assert!(value_error(&ok).is_none());
    }

    #[test]
    fn parse_data_line_done_and_ignore() {
        assert!(matches!(parse_data_line("data: [DONE]"), DataLine::Done));
        assert!(matches!(parse_data_line("event: error"), DataLine::Ignore));
        match parse_data_line(r#"data: {"error":{"message":"nope"}}"#) {
            DataLine::Json(value) => assert_eq!(value_error(&value).as_deref(), Some("nope")),
            other => panic!("expected json, got {other:?}"),
        }
    }

    #[test]
    fn drain_lines_keeps_a_partial_tail() {
        let mut buf = "data: one\ndata: two".to_string();
        assert_eq!(drain_lines(&mut buf), vec!["data: one".to_string()]);
        assert_eq!(flush_tail(&mut buf).as_deref(), Some("data: two"));
        assert!(buf.is_empty());
    }

    #[test]
    fn encode_path_segment_leaves_plain_model_ids() {
        assert_eq!(encode_path_segment("gemini-2.0-flash"), "gemini-2.0-flash");
        assert_eq!(encode_path_segment("models/foo bar"), "models%2Ffoo%20bar");
    }

    #[test]
    fn retry_after_seconds_capped() {
        assert_eq!(parse_retry_after("7"), Some(7));
        assert_eq!(parse_retry_after(" 12 "), Some(12));
        assert_eq!(parse_retry_after("9999"), Some(MAX_BACKOFF_SECS));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2025 07:28:00 GMT"), None); // date form not parsed
    }

    #[tokio::test]
    async fn retry_loop_recovers_after_two_429s() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            for i in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap_or(0); // drain request headers
                let resp = if i < 2 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let url = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let req = Request::new(reqwest::Method::POST, url);
        let resp = send_with_retry(&client(), &req, "mock").await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");
        server.await.unwrap();
    }

    fn openai_resolved(port: u16) -> Resolved {
        Resolved {
            id: "openai".into(),
            name: "OpenAI".into(),
            kind: Kind::OpenAi,
            base_url: format!("http://127.0.0.1:{port}"),
            api_key: "sk-test".into(),
            model: "gpt-test".into(),
            temperature: None,
            requires_key: true,
        }
    }

    async fn serve_once(body: &str, status: &str) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let payload = body.to_string();
        let status = status.to_string();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await.unwrap_or(0);
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        (port, server)
    }

    #[tokio::test]
    async fn openai_stream_surfaces_error_payload() {
        let body = "data: {\"error\":{\"message\":\"quota exceeded\"}}\n\n";
        let (port, server) = serve_once(body, "200 OK").await;
        let err = generate_openai_stream(&client(), &openai_resolved(port), "hi", &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.contains("quota exceeded"), "{err}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn openai_stream_reads_a_delta_without_a_trailing_newline() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}";
        let (port, server) = serve_once(body, "200 OK").await;
        let mut chunks = Vec::new();
        let text = generate_openai_stream(&client(), &openai_resolved(port), "hi", &mut |delta| {
            chunks.push(delta.to_string());
        })
        .await
        .unwrap();
        assert_eq!(text, "Hi");
        assert_eq!(chunks, vec!["Hi".to_string()]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn openai_http_error_includes_provider_message() {
        let body = "{\"error\":{\"message\":\"bad key\"}}";
        let (port, server) = serve_once(body, "401 Unauthorized").await;
        let err = generate_openai_stream(&client(), &openai_resolved(port), "hi", &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.contains("bad key"), "{err}");
        assert!(err.contains("401"), "{err}");
        server.await.unwrap();
    }
}

#[allow(dead_code)]
pub async fn generate(resolved: &Resolved, prompt: &str) -> Result<String, String> {
    generate_stream(resolved, prompt, |_| {}).await
}

pub async fn generate_stream<F>(
    resolved: &Resolved,
    prompt: &str,
    mut on_chunk: F,
) -> Result<String, String>
where
    F: FnMut(&str) + Send,
{
    if resolved.model.trim().is_empty() {
        return Err(format!("No model selected for {}", resolved.name));
    }
    if let Some(err) = missing_key_error(resolved) {
        return Err(err);
    }
    let http = client();
    let raw = match resolved.kind {
        Kind::OpenAi => generate_openai_stream(&http, resolved, prompt, &mut on_chunk).await?,
        Kind::Anthropic => generate_anthropic_stream(&http, resolved, prompt, &mut on_chunk).await?,
        Kind::Gemini => generate_gemini_stream(&http, resolved, prompt, &mut on_chunk).await?,
        Kind::Ollama => generate_ollama_stream(&http, resolved, prompt, &mut on_chunk).await?,
    };
    Ok(strip_think_blocks(&raw))
}

async fn generate_openai_stream<F>(
    http: &Client,
    r: &Resolved,
    prompt: &str,
    on_chunk: &mut F,
) -> Result<String, String>
where
    F: FnMut(&str) + Send,
{
    let mut body = json!({
        "model": r.model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": true,
    });
    if let Some(t) = r.temperature {
        body["temperature"] = json!(t);
    }
    let mut builder = http.post(format!("{}/chat/completions", r.base_url));
    if !r.api_key.trim().is_empty() {
        builder = builder.bearer_auth(&r.api_key);
    }
    let req = builder
        .json(&body)
        .build()
        .map_err(|e| format!("{} request failed: {}", r.name, e))?;
    let resp = send_with_retry(http, &req, &r.name).await?;

    let status = resp.status();
    if !status.is_success() {
        return Err(read_http_error(&r.name, status, resp).await);
    }

    let mut full_text = String::new();
    for_each_line(resp, &r.name, |line| {
        match parse_data_line(line) {
            DataLine::Ignore => Ok(false),
            DataLine::Done => Ok(true),
            DataLine::Json(value) => {
                if let Some(msg) = value_error(&value) {
                    return Err(format!("{}: {msg}", r.name));
                }
                if let Some(delta) = value
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("delta"))
                    .and_then(|d| d.get("content"))
                    .and_then(|s| s.as_str())
                {
                    append_delta(&mut full_text, delta, on_chunk);
                }
                Ok(false)
            }
        }
    })
    .await?;

    Ok(full_text)
}

async fn generate_anthropic_stream<F>(
    http: &Client,
    r: &Resolved,
    prompt: &str,
    on_chunk: &mut F,
) -> Result<String, String>
where
    F: FnMut(&str) + Send,
{
    let mut body = json!({
        "model": r.model,
        "max_tokens": 8192,
        "messages": [{"role": "user", "content": prompt}],
        "stream": true,
    });
    if let Some(t) = r.temperature {
        body["temperature"] = json!(t);
    }
    let mut builder = http
        .post(format!("{}/messages", r.base_url))
        .header("anthropic-version", "2023-06-01");
    if !r.api_key.trim().is_empty() {
        builder = builder.header("x-api-key", &r.api_key);
    }
    let req = builder
        .json(&body)
        .build()
        .map_err(|e| format!("{} request failed: {}", r.name, e))?;
    let resp = send_with_retry(http, &req, &r.name).await?;

    let status = resp.status();
    if !status.is_success() {
        return Err(read_http_error(&r.name, status, resp).await);
    }

    let mut full_text = String::new();
    for_each_line(resp, &r.name, |line| {
        match parse_data_line(line) {
            DataLine::Ignore | DataLine::Done => Ok(false),
            DataLine::Json(value) => {
                if let Some(msg) = value_error(&value) {
                    return Err(format!("{}: {msg}", r.name));
                }
                let ev_type = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if ev_type == "content_block_delta" {
                    if let Some(delta) = value
                        .get("delta")
                        .and_then(|d| d.get("text"))
                        .and_then(|s| s.as_str())
                    {
                        append_delta(&mut full_text, delta, on_chunk);
                    }
                }
                Ok(false)
            }
        }
    })
    .await?;

    Ok(full_text)
}

async fn generate_gemini_stream<F>(
    http: &Client,
    r: &Resolved,
    prompt: &str,
    on_chunk: &mut F,
) -> Result<String, String>
where
    F: FnMut(&str) + Send,
{
    let mut body = json!({
        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
    });
    if let Some(t) = r.temperature {
        body["generationConfig"] = json!({"temperature": t});
    }
    let mut builder = http.post(format!(
        "{}/models/{}:streamGenerateContent?alt=sse",
        r.base_url,
        encode_path_segment(&r.model)
    ));
    if !r.api_key.trim().is_empty() {
        builder = builder.header("x-goog-api-key", &r.api_key);
    }
    let req = builder
        .json(&body)
        .build()
        .map_err(|e| format!("{} request failed: {}", r.name, e))?;
    let resp = send_with_retry(http, &req, &r.name).await?;

    let status = resp.status();
    if !status.is_success() {
        return Err(read_http_error(&r.name, status, resp).await);
    }

    let mut full_text = String::new();
    for_each_line(resp, &r.name, |line| {
        match parse_data_line(line) {
            DataLine::Ignore | DataLine::Done => Ok(false),
            DataLine::Json(value) => {
                if let Some(msg) = value_error(&value) {
                    return Err(format!("{}: {msg}", r.name));
                }
                if let Some(parts) = value
                    .get("candidates")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("content"))
                    .and_then(|c| c.get("parts"))
                    .and_then(|p| p.as_array())
                {
                    for part in parts {
                        if part.get("thought").and_then(|t| t.as_bool()) == Some(true) {
                            continue;
                        }
                        if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                            append_delta(&mut full_text, txt, on_chunk);
                        }
                    }
                }
                Ok(false)
            }
        }
    })
    .await?;

    Ok(full_text)
}

async fn generate_ollama_stream<F>(
    http: &Client,
    r: &Resolved,
    prompt: &str,
    on_chunk: &mut F,
) -> Result<String, String>
where
    F: FnMut(&str) + Send,
{
    let mut body = json!({"model": r.model, "prompt": prompt, "stream": true});
    if let Some(t) = r.temperature {
        body["options"] = json!({"temperature": t});
    }
    let req = http
        .post(format!("{}/api/generate", r.base_url))
        .json(&body)
        .build()
        .map_err(|e| format!("{} request failed: {}", r.name, e))?;
    let resp = send_with_retry(http, &req, &r.name).await?;

    let status = resp.status();
    if !status.is_success() {
        return Err(read_http_error(&r.name, status, resp).await);
    }

    let mut full_text = String::new();
    for_each_line(resp, &r.name, |line| {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        if let Some(msg) = value_error(&value) {
            return Err(format!("{}: {msg}", r.name));
        }
        if let Some(delta) = value.get("response").and_then(|item| item.as_str()) {
            append_delta(&mut full_text, delta, on_chunk);
        }
        Ok(false)
    })
    .await?;

    Ok(full_text)
}

pub async fn list_models(r: &Resolved) -> Result<Vec<String>, String> {
    let http = client();
    let url = match r.kind {
        Kind::Ollama => format!("{}/api/tags", r.base_url),
        Kind::Gemini => format!("{}/models", r.base_url),
        Kind::Anthropic => format!("{}/models", r.base_url),
        Kind::OpenAi => format!("{}/models", r.base_url),
    };
    let mut req = http.get(&url);
    if !r.api_key.trim().is_empty() {
        match r.kind {
            Kind::OpenAi => req = req.bearer_auth(&r.api_key),
            Kind::Anthropic => req = req.header("x-api-key", &r.api_key),
            Kind::Gemini => req = req.header("x-goog-api-key", &r.api_key),
            Kind::Ollama => {}
        }
    }
    if r.kind == Kind::Anthropic {
        req = req.header("anthropic-version", "2023-06-01");
    }
    let req = req.build().map_err(|e| format!("{} request failed: {e}", r.name))?;
    let resp = send_with_retry(&http, &req, &r.name).await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(read_http_error(&r.name, status, resp).await);
    }
    let text = resp
        .text()
        .await
        .map_err(|err| format!("{} model list could not be read: {err}", r.name))?;
    let payload: Value = serde_json::from_str(&text)
        .map_err(|_| format!("{} returned a model list that was not JSON", r.name))?;
    let items = payload
        .get("data")
        .or_else(|| payload.get("models"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut ids: Vec<String> = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").or_else(|| item.get("name"))?.as_str()?;
            let id = id.strip_prefix("models/").unwrap_or(id);
            if r.kind == Kind::Gemini {
                let ok = item
                    .get("supportedGenerationMethods")
                    .and_then(|m| m.as_array())
                    .map(|m| {
                        m.iter()
                            .any(|x| x.as_str() == Some("generateContent"))
                    })
                    .unwrap_or(false);
                if !ok {
                    return None;
                }
            }
            Some(id.to_string())
        })
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}
