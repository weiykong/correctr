use futures_util::StreamExt;
use reqwest::{Client, Request, Response, StatusCode};
use serde_json::{json, Value};
use std::sync::OnceLock;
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
        known_models: &["claude-sonnet-4-5", "claude-haiku-4-5", "claude-opus-4-1"],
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

/// Removes `<think>…</think>` reasoning blocks from a *stream* of text.
///
/// The tag can be split across chunk boundaries, so the filter holds back any
/// trailing text that could still grow into a tag and releases it once it is
/// known to be ordinary text. Without this, a reasoning model shows its
/// scratchpad in the live diff and it only disappears when the whole answer
/// has arrived.
#[derive(Default)]
pub struct ThinkFilter {
    pending: String,
    in_think: bool,
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

impl ThinkFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk of the stream, get back the part that is safe to show.
    pub fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        let mut out = String::new();
        loop {
            if self.in_think {
                match self.pending.find(THINK_CLOSE) {
                    Some(i) => {
                        self.pending.drain(..i + THINK_CLOSE.len());
                        self.in_think = false;
                    }
                    None => {
                        // Inside a reasoning block: drop everything but a
                        // possible partial closing tag.
                        let keep = partial_suffix_len(&self.pending, THINK_CLOSE);
                        let drop = self.pending.len() - keep;
                        self.pending.drain(..drop);
                        break;
                    }
                }
            } else {
                match self.pending.find(THINK_OPEN) {
                    Some(i) => {
                        out.push_str(&self.pending[..i]);
                        self.pending.drain(..i + THINK_OPEN.len());
                        self.in_think = true;
                    }
                    None => {
                        // Keep back only what could still become a tag.
                        let keep = partial_suffix_len(&self.pending, THINK_OPEN);
                        let cut = self.pending.len() - keep;
                        out.push_str(&self.pending[..cut]);
                        self.pending.drain(..cut);
                        break;
                    }
                }
            }
        }
        out
    }

    /// Flush what is left when the stream ends. An unterminated reasoning
    /// block is dropped, exactly like the whole-text filter does.
    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        if self.in_think {
            String::new()
        } else {
            rest
        }
    }
}

/// Length of the longest suffix of `text` that is a proper prefix of `tag`.
fn partial_suffix_len(text: &str, tag: &str) -> usize {
    let max = tag.len().saturating_sub(1);
    (1..=max)
        .rev()
        .find(|n| text.ends_with(&tag[..*n]))
        .unwrap_or(0)
}

/// Decodes streaming byte chunks into UTF-8 text without corrupting a
/// multi-byte character that was split across chunks.
///
/// TCP/SSE chunks cut wherever they like; `String::from_utf8_lossy` on each
/// chunk in isolation turned the split halves of `é`, `中`, `🎉`… into U+FFFD
/// replacement characters in the middle of the user's translated text. This
/// holds the trailing partial character back until its rest arrives.
struct Utf8Chunks {
    buf: Vec<u8>,
}

impl Utf8Chunks {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Feed one chunk, get back the text that is now known to be complete.
    fn push(&mut self, chunk: &[u8]) -> String {
        self.buf.extend_from_slice(chunk);
        let mut out = String::new();
        while !self.buf.is_empty() {
            match std::str::from_utf8(&self.buf) {
                Ok(s) => {
                    out.push_str(s);
                    self.buf.clear();
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid > 0 {
                        out.push_str(std::str::from_utf8(&self.buf[..valid]).unwrap_or_default());
                        self.buf.drain(..valid);
                        continue;
                    }
                    // The error is at byte 0. Hold it back while it could
                    // still grow into a valid multi-byte char (a `None`
                    // error_len and fewer than 4 bytes buffered); anything
                    // else is genuinely invalid — decode the byte lossily
                    // and move on, so a corrupt byte early in a long stream
                    // cannot wedge the decoder and swallow the rest.
                    if e.error_len().is_some() || self.buf.len() >= 4 {
                        out.push(char::REPLACEMENT_CHARACTER);
                        self.buf.remove(0);
                    } else {
                        break;
                    }
                }
            }
        }
        out
    }
}

/// Accumulates the model output and hands the caller the visible part only,
/// with reasoning blocks stripped as they arrive.
struct StreamSink<'a, F: FnMut(&str) + Send> {
    filter: ThinkFilter,
    full: String,
    on_chunk: &'a mut F,
}

impl<'a, F: FnMut(&str) + Send> StreamSink<'a, F> {
    fn new(on_chunk: &'a mut F) -> Self {
        Self {
            filter: ThinkFilter::new(),
            full: String::new(),
            on_chunk,
        }
    }

    fn push(&mut self, delta: &str) {
        let visible = self.filter.push(delta);
        if !visible.is_empty() {
            self.full.push_str(&visible);
            (self.on_chunk)(&visible);
        }
    }

    fn finish(mut self) -> String {
        let tail = self.filter.finish();
        if !tail.is_empty() {
            self.full.push_str(&tail);
            (self.on_chunk)(&tail);
        }
        self.full
    }
}

pub fn client() -> Client {
    // One shared client: a fresh Client per request meant a fresh connection
    // pool per request — no keep-alive reuse and a pool to tear down every
    // time. Client is an Arc; the clone is cheap.
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                // Each read resets this, so a stream can run longer than 90s
                // as long as tokens keep arriving. Total time is capped.
                .read_timeout(Duration::from_secs(90))
                .timeout(Duration::from_secs(600))
                .build()
                .unwrap_or_default()
        })
        .clone()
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
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(|s| s.min(MAX_BACKOFF_SECS))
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

/// Provider error object embedded in a 200 SSE/JSON line. `error: null` is not an error.
fn value_error(value: &Value) -> Option<String> {
    let err = value.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(text) = err.as_str() {
        let text = text.trim();
        return if text.is_empty() {
            None
        } else {
            Some(text.to_string())
        };
    }
    let message = err
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .trim();
    if message.is_empty() {
        Some("the provider returned an error".to_string())
    } else {
        Some(message.to_string())
    }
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
        Kind::Anthropic => {
            generate_anthropic_stream(&http, resolved, prompt, &mut on_chunk).await?
        }
        Kind::Gemini => generate_gemini_stream(&http, resolved, prompt, &mut on_chunk).await?,
        Kind::Ollama => generate_ollama_stream(&http, resolved, prompt, &mut on_chunk).await?,
    };
    Ok(strip_think_blocks(&raw))
}

/// End the stream with a newline, so the line loops also parse a last line the
/// server left unterminated (and flush any bytes the UTF-8 decoder held back).
fn with_final_newline<B: From<&'static str>, E>(
    stream: impl futures_util::Stream<Item = Result<B, E>> + Unpin,
) -> impl futures_util::Stream<Item = Result<B, E>> + Unpin {
    stream.chain(futures_util::stream::iter([Ok(B::from("\n"))]))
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

    let mut stream = with_final_newline(resp.bytes_stream());
    let mut sink = StreamSink::new(on_chunk);
    let mut line_buf = String::new();
    let mut utf8 = Utf8Chunks::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| stream_err(&r.name, &e))?;
        line_buf.push_str(&utf8.push(&chunk));

        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim().to_string();
            line_buf = line_buf[pos + 1..].to_string();

            if line.is_empty() {
                continue;
            }
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data == "[DONE]" {
                    break;
                }
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if let Some(message) = value_error(&v) {
                        return Err(format!("{}: {message}", r.name));
                    }
                    if let Some(delta) = v
                        .get("choices")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("delta"))
                        .and_then(|d| d.get("content"))
                        .and_then(|s| s.as_str())
                    {
                        sink.push(delta);
                    }
                }
            }
        }
    }

    Ok(sink.finish())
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

    let mut stream = with_final_newline(resp.bytes_stream());
    let mut sink = StreamSink::new(on_chunk);
    let mut line_buf = String::new();
    let mut utf8 = Utf8Chunks::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| stream_err(&r.name, &e))?;
        line_buf.push_str(&utf8.push(&chunk));

        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim().to_string();
            line_buf = line_buf[pos + 1..].to_string();

            if line.is_empty() {
                continue;
            }
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if let Some(message) = value_error(&v) {
                        return Err(format!("{}: {message}", r.name));
                    }
                    let ev_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if ev_type == "content_block_delta" {
                        if let Some(delta) = v
                            .get("delta")
                            .and_then(|d| d.get("text"))
                            .and_then(|s| s.as_str())
                        {
                            sink.push(delta);
                        }
                    }
                }
            }
        }
    }

    Ok(sink.finish())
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

    let mut stream = with_final_newline(resp.bytes_stream());
    let mut sink = StreamSink::new(on_chunk);
    let mut line_buf = String::new();
    let mut utf8 = Utf8Chunks::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| stream_err(&r.name, &e))?;
        line_buf.push_str(&utf8.push(&chunk));

        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim().to_string();
            line_buf = line_buf[pos + 1..].to_string();

            if line.is_empty() {
                continue;
            }
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    if let Some(message) = value_error(&v) {
                        return Err(format!("{}: {message}", r.name));
                    }
                    if let Some(parts) = v
                        .get("candidates")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("content"))
                        .and_then(|c| c.get("parts"))
                        .and_then(|p| p.as_array())
                    {
                        for part in parts {
                            if part.get("thought").and_then(|t| t.as_bool()) != Some(true) {
                                if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                                    sink.push(txt);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(sink.finish())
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

    let mut stream = with_final_newline(resp.bytes_stream());
    let mut sink = StreamSink::new(on_chunk);
    let mut line_buf = String::new();
    let mut utf8 = Utf8Chunks::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| stream_err(&r.name, &e))?;
        line_buf.push_str(&utf8.push(&chunk));

        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim().to_string();
            line_buf = line_buf[pos + 1..].to_string();

            if line.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(message) = value_error(&v) {
                    return Err(format!("{}: {message}", r.name));
                }
                if let Some(delta) = v.get("response").and_then(|r| r.as_str()) {
                    sink.push(delta);
                }
            }
        }
    }

    Ok(sink.finish())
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
    let req = req
        .build()
        .map_err(|e| format!("{} request failed: {e}", r.name))?;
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
                    .map(|m| m.iter().any(|x| x.as_str() == Some("generateContent")))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_chunks_survive_split_multibyte_chars() {
        // A chunk boundary inside a character used to become U+FFFD: cut at
        // every byte position, inside "é", "中" and "🎉" included.
        let s = "aé中b🎉";
        let bytes = s.as_bytes();
        for cut in 0..=bytes.len() {
            let mut d = Utf8Chunks::new();
            let mut out = d.push(&bytes[..cut]);
            out.push_str(&d.push(&bytes[cut..]));
            assert_eq!(out, s, "cut at byte {cut}");
        }
    }

    #[test]
    fn utf8_chunks_do_not_wedge_on_invalid_bytes() {
        // A byte that can never start a character must be decoded lossily
        // and dropped, not held back forever (which would grow the buffer
        // unboundedly and swallow the rest of the stream).
        let mut d = Utf8Chunks::new();
        let mut out = d.push(&[0xFF, b'o']);
        out.push_str(&d.push(b"k"));
        assert_eq!(out, "\u{FFFD}ok");
    }

    #[test]
    fn utf8_chunks_pass_ascii_through_unchanged() {
        let mut d = Utf8Chunks::new();
        let mut out = d.push(b"hello ");
        out.push_str(&d.push(b"world"));
        assert_eq!(out, "hello world");
    }

    #[test]
    fn strip_think_blocks_closed() {
        assert_eq!(
            strip_think_blocks(
                "<think>plan
</think>

Result"
            ),
            "Result"
        );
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
        assert_eq!(
            find_provider("anthropic").map(|p| p.kind),
            Some(Kind::Anthropic)
        );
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
    fn retry_after_seconds_capped() {
        assert_eq!(parse_retry_after("7"), Some(7));
        assert_eq!(parse_retry_after(" 12 "), Some(12));
        assert_eq!(parse_retry_after("9999"), Some(MAX_BACKOFF_SECS));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2025 07:28:00 GMT"), None); // date form not parsed
    }

    #[test]
    fn think_filter_strips_a_complete_block() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("a<think>hidden</think>b"), "ab");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn think_filter_hides_a_block_that_spans_chunks() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("visible <thi"), "visible ");
        assert_eq!(f.push("nk>secret"), "");
        assert_eq!(f.push("</think> after"), " after");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn think_filter_keeps_a_partial_tag_that_never_becomes_one() {
        let mut f = ThinkFilter::new();
        // "a < b" is not a tag: it must not be swallowed.
        assert_eq!(f.push("a < b"), "a < b");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn think_filter_holds_back_a_trailing_angle_bracket() {
        let mut f = ThinkFilter::new();
        // The "<" could still become "<think>" once more text arrives.
        assert_eq!(f.push("a <"), "a ");
        assert_eq!(f.push("b"), "<b");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn think_filter_drops_an_unterminated_block() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("keep<think>leak"), "keep");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn think_filter_closes_a_block_split_at_the_closing_tag() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("x<think>mid</thi"), "x");
        assert_eq!(f.push("nk>y"), "y");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn think_filter_passes_plain_text_through_unchanged() {
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("Hello "), "Hello ");
        assert_eq!(f.push("world"), "world");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn stream_sink_never_hands_a_reasoning_block_to_the_caller() {
        let mut seen = String::new();
        let mut collect = |chunk: &str| seen.push_str(chunk);
        let mut sink = StreamSink::new(&mut collect);
        sink.push("<think>reasoning</think>");
        sink.push("answer");
        assert_eq!(sink.finish(), "answer");
        assert_eq!(seen, "answer");
    }

    /// A mock OpenAI-compatible server that streams the given SSE lines.
    async fn mock_sse_server(lines: Vec<String>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap_or(0);
            let mut body = String::new();
            for line in lines {
                body.push_str("data: ");
                body.push_str(&line);
                body.push_str("\n\n");
            }
            body.push_str("data: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        format!("http://127.0.0.1:{port}/v1")
    }

    fn sse(content: &str) -> String {
        format!(
            "{{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}",
            content
        )
    }

    #[tokio::test]
    async fn streamed_chunks_never_carry_a_reasoning_block() {
        let base_url = mock_sse_server(vec![
            sse("<think>"),
            sse("secret reasoning"),
            sse("</think>"),
            sse("The answer"),
        ])
        .await;

        let resolved = Resolved {
            id: "test".into(),
            name: "test".into(),
            kind: Kind::OpenAi,
            base_url,
            api_key: "k".into(),
            model: "m".into(),
            temperature: None,
            requires_key: false,
        };

        let mut seen = String::new();
        let text = generate_stream(&resolved, "prompt", |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(text, "The answer");
        assert_eq!(
            seen, "The answer",
            "the caller must never see the reasoning"
        );
        assert!(!seen.contains("secret"));
    }

    #[tokio::test]
    async fn a_think_block_split_across_chunks_is_still_hidden() {
        let base_url =
            mock_sse_server(vec![sse("<thi"), sse("nk>hidden"), sse("</think>ok")]).await;

        let resolved = Resolved {
            id: "test".into(),
            name: "test".into(),
            kind: Kind::OpenAi,
            base_url,
            api_key: "k".into(),
            model: "m".into(),
            temperature: None,
            requires_key: false,
        };

        let mut seen = String::new();
        let text = generate_stream(&resolved, "prompt", |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(text, "ok");
        assert_eq!(seen, "ok");
    }

    /// A server that streams `count` chunks, one per `delay_ms`, and reports
    /// how many it managed to send before the client went away.
    async fn slow_server(
        count: usize,
        delay_ms: u64,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = std::sync::Arc::new(AtomicUsize::new(0));

        let counter = sent.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap_or(0);
            let headers =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            if sock.write_all(headers.as_bytes()).await.is_err() {
                return;
            }
            for i in 0..count {
                let line =
                    format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{i}\"}}}}]}}\n\n");
                if sock.write_all(line.as_bytes()).await.is_err() {
                    break; // the client hung up
                }
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        });

        (format!("http://127.0.0.1:{port}/v1"), sent)
    }

    #[tokio::test]
    async fn aborting_the_request_stops_the_stream() {
        use std::sync::atomic::Ordering;

        let (base_url, sent) = slow_server(50, 20).await;
        let resolved = Resolved {
            id: "test".into(),
            name: "test".into(),
            kind: Kind::OpenAi,
            base_url,
            api_key: "k".into(),
            model: "m".into(),
            temperature: None,
            requires_key: false,
        };

        let handle = tokio::spawn(async move {
            let mut seen = String::new();
            let _ = generate_stream(&resolved, "prompt", |chunk| seen.push_str(chunk)).await;
            seen
        });

        // Let a few chunks through, then cancel the request the way a
        // dismissed preview does. Poll rather than sleep a fixed time: client
        // setup on a cold CI runner can take longer than the first chunk.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sent.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            sent.load(Ordering::SeqCst) > 0,
            "the stream never started, so the test would prove nothing"
        );
        handle.abort();
        let _ = handle.await;

        // Wait long enough for the *whole* stream to have been sent if the
        // request had not been cancelled: the server must have stopped early.
        // This is what stops the billing.
        tokio::time::sleep(std::time::Duration::from_millis(50 * 20 + 400)).await;
        let after_abort = sent.load(Ordering::SeqCst);
        assert!(
            after_abort < 50,
            "the server kept streaming after the request was cancelled ({after_abort}/50 chunks)"
        );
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

    #[test]
    fn value_error_reads_provider_shapes() {
        let openai: Value =
            serde_json::from_str(r#"{"error":{"message":"quota exceeded"}}"#).unwrap();
        assert_eq!(value_error(&openai).as_deref(), Some("quota exceeded"));
        let anthropic: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"api_error","message":"overloaded"}}"#,
        )
        .unwrap();
        assert_eq!(value_error(&anthropic).as_deref(), Some("overloaded"));
        let ollama: Value = serde_json::from_str(r#"{"error":"model not found"}"#).unwrap();
        assert_eq!(value_error(&ollama).as_deref(), Some("model not found"));
        let ok: Value = serde_json::from_str(r#"{"error":null,"choices":[]}"#).unwrap();
        assert!(value_error(&ok).is_none());
    }

    #[test]
    fn encode_path_segment_leaves_plain_model_ids() {
        assert_eq!(encode_path_segment("gemini-2.0-flash"), "gemini-2.0-flash");
        assert_eq!(encode_path_segment("models/foo bar"), "models%2Ffoo%20bar");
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

    #[tokio::test]
    async fn ollama_stream_surfaces_an_unterminated_error() {
        let (port, server) = serve_once("{\"error\":\"model not found\"}", "200 OK").await;
        let mut resolved = openai_resolved(port);
        resolved.kind = Kind::Ollama;
        let err = generate_ollama_stream(&client(), &resolved, "hi", &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.contains("model not found"), "{err}");
        server.await.unwrap();
    }
}
