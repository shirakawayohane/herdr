//! fork: the question sheet, a local web page for one pane's asks.
//!
//! The board has room for one line per ask, which is rarely enough to answer
//! from. Each pane with asks therefore gets a page at
//! `http://127.0.0.1:<port>/<secret>/<pane id>` that shows every ask with the
//! detail and options its agent wrote (`crate::board`), keeps the user's
//! drafts, and sends the answers to the pane as the agent's next prompt. The
//! board links to it (`PaneBoard::sheet_url`). Images an ask's detail embeds
//! from local files (screenshots, mockups) are served too, but only the files
//! that pane's asks name, and the ones the user pasted (`images`). Paths
//! written on the sheet open with a click (`paths`).
//!
//! A question can also be talked over before it is answered, in a copy of the
//! pane's session that leaves the session itself untouched (`chat`).
//!
//! `/<secret>` lists every pane that is waiting for an answer. Behind a
//! tunnel the sheets also open on a phone (`phone`), where files named on
//! them are shown in the browser (`view`).
//!
//! The page is served by the Herdr server but is only an API client: it reads
//! the board with `pane.get` and delivers answers with `agent.prompt`.
//!
//! Anything that can reach the port could otherwise type into an agent, so
//! the listener binds loopback only, every path starts with a secret kept in
//! a file only the user can read, the `Host` header must name the loopback
//! address (DNS rebinding) or the tunnel's name, and answers must be same-origin JSON posts. The
//! port and secret are kept across restarts and live handoff so open pages
//! and links on boards keep working.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::api::client::ApiClient;
use crate::api::schema::{
    AgentPromptParams, Method, PaneListParams, PaneProcessInfoParams, PaneSendInputParams,
    PaneTarget, Request,
};

mod asks;
mod chat;
mod images;
mod paths;
mod phone;
mod view;

const PAGE: &str = include_str!("sheet/page.html");
const LIST_PAGE: &str = include_str!("sheet/list.html");
const STATE_FILE: &str = "sheet.json";
const MAX_HEADER_BYTES: u64 = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_ANSWER_CHARS: usize = 8000;
/// Texts one request may ask about, and how long each may be.
const MAX_PATH_TEXTS: usize = 100;
const MAX_PATH_CHARS: usize = 1000;
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the previous server may keep the port during a live handoff.
const REBIND_ATTEMPTS: u32 = 60;
const REBIND_INTERVAL: Duration = Duration::from_millis(250);

/// Where the sheets are served. `None` until `start` runs, and in tests.
static ENDPOINT: Mutex<Option<Endpoint>> = Mutex::new(None);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    secret: String,
    /// The tunnel's name (`phone`), looked up for each request.
    #[serde(skip)]
    phone_host: Option<String>,
}

impl Endpoint {
    fn url_for(&self, pane_id: &str) -> Option<String> {
        valid_pane_id(pane_id)
            .then(|| format!("http://127.0.0.1:{}/{}/{pane_id}", self.port, self.secret))
    }

    fn serves_host(&self, host: &str) -> bool {
        host == format!("127.0.0.1:{}", self.port)
            || host == format!("localhost:{}", self.port)
            || self.is_phone(host)
    }

    fn is_phone(&self, host: &str) -> bool {
        self.phone_host.as_deref() == Some(host)
    }

    fn serves_origin(&self, origin: &str) -> bool {
        match origin.split_once("://") {
            Some(("https", host)) => self.is_phone(host),
            Some(("http", host)) => self.serves_host(host) && !self.is_phone(host),
            _ => false,
        }
    }

    fn phone_url_for(&self, pane_id: &str) -> Option<String> {
        let host = self.phone_host.as_deref()?;
        Some(format!("https://{host}/{}/{pane_id}", self.secret))
    }
}

/// The question sheet of a pane, if sheets are being served.
pub(crate) fn url_for(pane_id: &str) -> Option<String> {
    endpoint()?.url_for(pane_id)
}

fn endpoint() -> Option<Endpoint> {
    ENDPOINT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn set_endpoint(endpoint: &Endpoint) {
    *ENDPOINT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(endpoint.clone());
}

fn valid_pane_id(pane_id: &str) -> bool {
    !pane_id.is_empty()
        && pane_id.len() <= 64
        && pane_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '-'))
}

/// Starts serving sheets for this server. Failing to is not fatal: boards
/// then simply have no sheet link.
pub(crate) fn start() {
    let path = crate::session::data_dir().join(STATE_FILE);
    let saved = load(&path);
    let mut endpoint = saved.clone().unwrap_or_else(|| Endpoint {
        port: 0,
        secret: new_secret(),
        phone_host: None,
    });
    let mut listener = None;
    if endpoint.port == 0 {
        match bind(0) {
            Ok((bound, port)) => {
                endpoint.port = port;
                listener = Some(bound);
            }
            Err(err) => {
                warn!(err = %err, "question sheets are unavailable: cannot listen on loopback");
                return;
            }
        }
    } else if let Ok((bound, _)) = bind(endpoint.port) {
        listener = Some(bound);
    }
    if saved.as_ref() != Some(&endpoint) {
        save(&path, &endpoint);
    }
    // Known before the port is ours again, so boards restored by a handoff
    // link to the sheet from their first snapshot.
    set_endpoint(&endpoint);
    let spawned = crate::thread_spawn::spawn_named("herdr-sheet", move || {
        let listener = match listener {
            Some(listener) => listener,
            None => match rebind(&mut endpoint, &path) {
                Some(listener) => listener,
                None => return,
            },
        };
        info!(port = endpoint.port, "question sheets listening");
        serve(&listener);
    });
    if let Err(err) = spawned {
        warn!(err = %err, "question sheets are unavailable: cannot start their thread");
    }
}

fn bind(port: u16) -> std::io::Result<(TcpListener, u16)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// Waits for the previous server to let go of the saved port, and moves to a
/// new one if it never does.
fn rebind(endpoint: &mut Endpoint, path: &Path) -> Option<TcpListener> {
    for _ in 0..REBIND_ATTEMPTS {
        std::thread::sleep(REBIND_INTERVAL);
        if let Ok((listener, _)) = bind(endpoint.port) {
            return Some(listener);
        }
    }
    match bind(0) {
        Ok((listener, port)) => {
            warn!(
                old = endpoint.port,
                new = port,
                "question sheet port was taken; links on open pages change"
            );
            endpoint.port = port;
            save(path, endpoint);
            set_endpoint(endpoint);
            Some(listener)
        }
        Err(err) => {
            warn!(err = %err, "question sheets are unavailable: cannot listen on loopback");
            None
        }
    }
}

fn load(path: &Path) -> Option<Endpoint> {
    let endpoint = serde_json::from_slice::<Endpoint>(&std::fs::read(path).ok()?).ok()?;
    let secret_ok =
        endpoint.secret.len() >= 32 && endpoint.secret.chars().all(|ch| ch.is_ascii_hexdigit());
    (secret_ok && endpoint.port != 0).then_some(endpoint)
}

fn save(path: &Path, endpoint: &Endpoint) {
    let result = (|| {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary: PathBuf = path.with_extension("json.tmp");
        let mut file = create_private(&temporary)?;
        file.write_all(&serde_json::to_vec(endpoint).map_err(std::io::Error::other)?)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if let Err(err) = result {
        warn!(path = %path.display(), err = %err, "could not save the question sheet endpoint");
    }
}

/// The secret is what keeps other local users away from the panes.
#[cfg(unix)]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    // The data directory is inside the user's profile.
    std::fs::File::create(path)
}

/// 128 bits nobody else on the machine can guess. `RandomState` is keyed from
/// the operating system's random source.
fn new_secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = Sha256::new();
    for _ in 0..4 {
        let random = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        hasher.update(random.to_le_bytes());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    hasher.update(now.as_nanos().to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn serve(listener: &TcpListener) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            // Out of descriptors or similar; do not spin.
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let spawned = crate::thread_spawn::spawn_named("herdr-sheet-conn", move || {
            if let Err(err) = handle_connection(stream) {
                debug!(err = %err, "question sheet connection failed");
            }
        });
        if let Err(err) = spawned {
            warn!(err = %err, "dropped a question sheet connection: cannot start a thread");
        }
    }
}

fn handle_connection(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let response = match (read_request(&stream), endpoint()) {
        (Ok(request), Some(mut endpoint)) => {
            endpoint.phone_host = phone::host();
            respond(&request, &endpoint, &mut HerdrApi)
        }
        (Err(err), _) if err.kind() == std::io::ErrorKind::InvalidData => {
            HttpResponse::error(400, "bad request")
        }
        (Err(err), _) => return Err(err),
        (_, None) => HttpResponse::error(503, "not ready"),
    };
    response.write_to(&mut stream)
}

#[derive(Debug, Default)]
struct HttpRequest {
    method: String,
    path: String,
    query: String,
    host: String,
    origin: Option<String>,
    range: Option<String>,
    content_type: String,
    body: Vec<u8>,
}

fn read_request(stream: impl Read) -> std::io::Result<HttpRequest> {
    let invalid = |message: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
    let mut head = BufReader::new(stream.take(MAX_HEADER_BYTES));
    let mut line = String::new();
    head.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(invalid("request line"));
    };
    let mut request = HttpRequest {
        method: method.to_string(),
        path: target.split(['?', '#']).next().unwrap_or("").to_string(),
        query: target
            .split('#')
            .next()
            .and_then(|target| target.split_once('?'))
            .map(|(_, query)| query.to_string())
            .unwrap_or_default(),
        ..HttpRequest::default()
    };
    let mut content_length = 0usize;
    loop {
        line.clear();
        if head.read_line(&mut line)? == 0 {
            return Err(invalid("headers too long or cut short"));
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            return Err(invalid("header"));
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => request.host = value.to_string(),
            "origin" => request.origin = Some(value.to_string()),
            "range" => request.range = Some(value.to_string()),
            "content-type" => request.content_type = value.to_ascii_lowercase(),
            "content-length" => {
                content_length = value.parse().map_err(|_| invalid("content-length"))?;
            }
            "transfer-encoding" => return Err(invalid("chunked bodies are not accepted")),
            _ => {}
        }
    }
    // Only a pasted image is ever large.
    let max_body = if request.content_type.starts_with("image/") {
        MAX_IMAGE_BYTES as usize
    } else {
        MAX_BODY_BYTES
    };
    if content_length > max_body {
        return Err(invalid("body too large"));
    }
    // The body may run past the header limit; lift it for exactly its length.
    let mut body = head.buffer().to_vec();
    let mut rest = head.into_inner();
    rest.set_limit(content_length.saturating_sub(body.len()) as u64);
    rest.read_to_end(&mut body)?;
    if body.len() < content_length {
        return Err(invalid("body cut short"));
    }
    body.truncate(content_length);
    request.body = body;
    Ok(request)
}

struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    /// Sent instead of `body`, without reading it into memory.
    file: Option<FileBody>,
    /// Further header lines, each ending in a line break.
    headers: String,
}

/// The next `count` bytes of an open file.
struct FileBody {
    file: std::fs::File,
    count: u64,
}

impl HttpResponse {
    fn new(content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type,
            body,
            file: None,
            headers: String::new(),
        }
    }

    fn html(page: &str) -> Self {
        Self::new("text/html; charset=utf-8", page.as_bytes().to_vec())
    }

    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            ..Self::new(
                "application/json; charset=utf-8",
                value.to_string().into_bytes(),
            )
        }
    }

    fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({ "error": message }))
    }

    fn write_to(&self, stream: &mut impl Write) -> std::io::Result<()> {
        let reason = match self.status {
            200 => "OK",
            206 => "Partial Content",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            409 => "Conflict",
            415 => "Unsupported Media Type",
            416 => "Range Not Satisfiable",
            503 => "Service Unavailable",
            _ => "Error",
        };
        // The URL carries the secret, so it must not leak through Referer,
        // caches, or frames, and the page loads nothing from elsewhere.
        write!(
            stream,
            "HTTP/1.1 {} {reason}\r\n\
             Content-Type: {}\r\n\
             Content-Length: {}\r\n\
             Cache-Control: no-store\r\n\
             Referrer-Policy: no-referrer\r\n\
             X-Content-Type-Options: nosniff\r\n\
             Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; \
             style-src 'unsafe-inline'; img-src 'self' https: data:; media-src 'self'; connect-src 'self'; \
             frame-ancestors 'none'; \
             base-uri 'none'; form-action 'none'\r\n\
             {}Connection: close\r\n\r\n",
            self.status,
            self.content_type,
            self.file
                .as_ref()
                .map_or(self.body.len() as u64, |part| part.count),
            self.headers
        )?;
        match &self.file {
            Some(part) => {
                std::io::copy(&mut (&part.file).take(part.count), stream)?;
            }
            None => stream.write_all(&self.body)?,
        }
        stream.flush()
    }
}

/// What the sheet needs from Herdr, behind a trait for tests.
trait SheetApi {
    /// The pane as `pane.get` reports it, or `None` when it is gone.
    fn pane(&mut self, pane_id: &str) -> Result<Option<Value>, String>;
    /// Every pane, as `pane.list` reports them.
    fn panes(&mut self) -> Result<Vec<Value>, String>;
    /// Sends `text` to the pane's agent as its next prompt.
    fn deliver(&mut self, pane_id: &str, text: &str) -> Result<(), String>;
    fn chats(&self) -> &chat::Chats;
    fn asks(&self) -> &asks::Asks;
    /// Where pasted images are kept.
    fn images_dir(&self) -> PathBuf;
    /// Opens a file on the user's screen.
    fn open(&mut self, path: &Path) -> Result<paths::Opened, String>;
}

fn respond(request: &HttpRequest, endpoint: &Endpoint, api: &mut dyn SheetApi) -> HttpResponse {
    if !endpoint.serves_host(&request.host) {
        return HttpResponse::error(403, "forbidden");
    }
    // The list of every pane's questions, and its data.
    if let Some(rest) = request
        .path
        .trim_matches('/')
        .strip_prefix(endpoint.secret.as_str())
    {
        match (request.method.as_str(), rest) {
            ("GET", "") => return HttpResponse::html(LIST_PAGE),
            ("GET", "/list") => {
                return match api.panes() {
                    Ok(panes) => HttpResponse::json(200, &list_data(&panes)),
                    Err(err) => HttpResponse::error(503, &err),
                }
            }
            _ => {}
        }
    }
    let mut segments = request.path.trim_matches('/').split('/');
    let (Some(secret), Some(pane_id), action, None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return HttpResponse::error(404, "not found");
    };
    if secret != endpoint.secret || !valid_pane_id(pane_id) {
        return HttpResponse::error(404, "not found");
    }
    match (request.method.as_str(), action) {
        ("GET", None) => HttpResponse::html(PAGE),
        ("GET", Some("data")) => match api.pane(pane_id) {
            Ok(Some(pane)) => {
                let mut data = sheet_data(pane_id, &pane, api);
                data["phone"] = json!(endpoint.phone_host.is_some());
                HttpResponse::json(200, &data)
            }
            Ok(None) => HttpResponse::error(404, "pane not found"),
            Err(err) => HttpResponse::error(503, &err),
        },
        ("GET", Some("file")) => image(request, pane_id, api),
        ("GET", Some("view")) => view_file(request, pane_id, api),
        ("GET", Some("phone")) => match endpoint
            .phone_url_for(pane_id)
            .and_then(|url| phone::code(&url))
        {
            Some(code) => HttpResponse::json(200, &code),
            None => HttpResponse::error(404, "スマホ用のアドレスが設定されていません。"),
        },
        ("POST", Some("answer")) => answer(request, endpoint, pane_id, api),
        ("POST", Some("image")) => paste(request, endpoint, api),
        ("POST", Some("paths")) => find_paths(request, endpoint, pane_id, api),
        // It would open on a screen the user is not at; the phone views it.
        ("POST", Some("open")) if endpoint.is_phone(&request.host) => {
            HttpResponse::error(403, "スマホからは Mac のファイルを開けません。")
        }
        ("POST", Some("open")) => open_path(request, endpoint, pane_id, api),
        ("POST", Some(action @ ("chat" | "chat-send" | "chat-stop" | "chat-close"))) => {
            talk(request, endpoint, pane_id, action, api)
        }
        (
            _,
            None
            | Some(
                "data" | "answer" | "image" | "file" | "view" | "phone" | "paths" | "open" | "chat"
                | "chat-send" | "chat-stop" | "chat-close",
            ),
        ) => HttpResponse::error(405, "method not allowed"),
        _ => HttpResponse::error(404, "not found"),
    }
}

/// The pane's questions, each with the key that follows it across the
/// agent's edits of its board (`asks`).
fn track(pane_id: &str, pane: &Value, api: &dyn SheetApi) -> asks::Tracked {
    let board = pane
        .pointer("/board/asks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let tracked = api.asks().track(pane_id, board, asks::now());
    // A question gone from the board for good takes its chat with it.
    api.chats().keep_only(pane_id, &tracked.keys());
    tracked
}

fn with_keys(asks: &[(String, Value)]) -> Vec<Value> {
    asks.iter()
        .map(|(key, ask)| {
            let mut ask = ask.clone();
            if let Some(fields) = ask.as_object_mut() {
                fields.insert("key".into(), Value::String(key.clone()));
            }
            ask
        })
        .collect()
}

/// The panes with questions, as the list page shows them.
fn list_data(panes: &[Value]) -> Value {
    let waiting = panes
        .iter()
        .filter_map(|pane| {
            let asks = pane.pointer("/board/asks")?.as_array()?;
            let text = |name: &str| {
                pane.get(name)
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
            };
            let name = ["label", "title", "terminal_title_stripped", "pane_id"]
                .iter()
                .find_map(|field| text(field))?;
            let asks = asks
                .iter()
                .map(|ask| json!({ "text": ask.get("text"), "kind": ask.get("kind") }))
                .collect::<Vec<_>>();
            (!asks.is_empty()).then(|| {
                json!({
                    "pane_id": pane.get("pane_id"),
                    "name": name,
                    "agent": text("display_agent").or_else(|| text("agent")),
                    "cwd": text("cwd"),
                    "asks": asks,
                })
            })
        })
        .collect::<Vec<_>>();
    json!({ "panes": waiting })
}

/// The part of a pane the page shows.
fn sheet_data(pane_id: &str, pane: &Value, api: &dyn SheetApi) -> Value {
    let field = |name: &str| pane.get(name).cloned().unwrap_or(Value::Null);
    let tracked = track(pane_id, pane, api);
    let mut board = pane.get("board").cloned().unwrap_or_else(|| json!({}));
    if let Some(fields) = board.as_object_mut() {
        fields.insert("asks".into(), Value::Array(with_keys(&tracked.on_board)));
    }
    json!({
        "chat": {
            "available": chat::Origin::of(pane).is_some(),
            "asks": api.chats().asks_with_chats(pane_id),
        },
        "pane": {
            "pane_id": field("pane_id"),
            "label": field("label"),
            "title": field("title"),
            "agent": pane.get("display_agent").or_else(|| pane.get("agent")).cloned().unwrap_or(Value::Null),
            "cwd": field("cwd"),
        },
        "board": board,
        // Questions the agent took off its board, still answerable.
        "left": with_keys(&tracked.left),
    })
}

fn path_asked_for(request: &HttpRequest) -> Option<String> {
    request
        .query
        .split('&')
        .find_map(|pair| pair.strip_prefix("path="))
        .map(percent_decode)
}

/// The contents of a file the sheet links to, for a phone (`view`).
fn view_file(request: &HttpRequest, pane_id: &str, api: &mut dyn SheetApi) -> HttpResponse {
    let Some(target) = path_asked_for(request) else {
        return view::refusal(400, "ファイルが指定されていません。");
    };
    match paths::exact(&target, &folders(pane_id, api)) {
        Some(path) => view::view(&path, request.range.as_deref()),
        None => view::refusal(404, &format!("ファイルが見つかりません: {target}")),
    }
}

/// A local image one of the pane's asks embeds. Nothing else on disk is
/// served, whatever path is asked for.
fn image(request: &HttpRequest, pane_id: &str, api: &mut dyn SheetApi) -> HttpResponse {
    let Some(path) = path_asked_for(request) else {
        return HttpResponse::error(400, "path is required");
    };
    let Some(content_type) = crate::board::image_content_type(&path) else {
        return HttpResponse::error(404, "not an image");
    };
    if images::owns(&api.images_dir(), &path) {
        return image_file(&path, content_type);
    }
    let pane = match api.pane(pane_id) {
        Ok(Some(pane)) => pane,
        Ok(None) => return HttpResponse::error(404, "pane not found"),
        Err(err) => return HttpResponse::error(503, &err),
    };
    let on_board = pane
        .pointer("/board/asks")
        .and_then(Value::as_array)
        .map(|asks| {
            asks.iter()
                .filter_map(|ask| ask.get("detail").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let named = on_board
        .iter()
        .chain(&api.asks().left_details(pane_id))
        .any(|detail| crate::board::image_targets(detail).contains(&path.as_str()));
    if !named {
        return HttpResponse::error(404, "not an image of this sheet");
    }
    image_file(&path, content_type)
}

fn image_file(path: &str, content_type: &'static str) -> HttpResponse {
    let too_large = std::fs::metadata(path).is_ok_and(|file| file.len() > MAX_IMAGE_BYTES);
    match std::fs::read(path) {
        Ok(body) if !too_large => HttpResponse::new(content_type, body),
        _ => HttpResponse::error(404, "image not found"),
    }
}

/// Saves an image the user pasted; the page then names it in the answer or
/// chat message it belongs to.
fn paste(request: &HttpRequest, endpoint: &Endpoint, api: &mut dyn SheetApi) -> HttpResponse {
    // Like JSON, an image content type cannot be sent cross-origin without a
    // preflight.
    if !request.content_type.starts_with("image/") {
        return HttpResponse::error(415, "画像ではありません。");
    }
    if let Err(refusal) = same_origin(request, endpoint) {
        return refusal;
    }
    match images::store(&api.images_dir(), &request.body) {
        Ok(path) => HttpResponse::json(200, &json!({ "path": path })),
        Err(err) => HttpResponse::error(415, &err),
    }
}

fn images_present<'a>(
    images: impl IntoIterator<Item = &'a String>,
    api: &dyn SheetApi,
) -> Result<(), HttpResponse> {
    let dir = api.images_dir();
    if images.into_iter().all(|path| images::owns(&dir, path)) {
        Ok(())
    } else {
        Err(HttpResponse::error(
            409,
            "貼った画像のファイルが見つかりません。画像を外して、貼り直してください。",
        ))
    }
}

#[derive(Debug, Deserialize)]
struct PathsBody {
    texts: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OpenBody {
    path: String,
}

/// Where the pane's relative paths may start from.
fn folders(pane_id: &str, api: &mut dyn SheetApi) -> Vec<PathBuf> {
    let pane = api.pane(pane_id).ok().flatten().unwrap_or(Value::Null);
    let mut folders = ["foreground_cwd", "cwd"]
        .iter()
        .filter_map(|field| pane.get(field).and_then(Value::as_str))
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    folders.dedup();
    folders
}

/// For each text, the existing file its start names, or null.
fn find_paths(
    request: &HttpRequest,
    endpoint: &Endpoint,
    pane_id: &str,
    api: &mut dyn SheetApi,
) -> HttpResponse {
    if let Err(refusal) = same_origin_json(request, endpoint) {
        return refusal;
    }
    let body = match serde_json::from_slice::<PathsBody>(&request.body) {
        Ok(body) if body.texts.len() <= MAX_PATH_TEXTS => body,
        _ => return HttpResponse::error(400, "形式が正しくありません。"),
    };
    let folders = folders(pane_id, api);
    let found = body
        .texts
        .iter()
        .map(|text| {
            if text.chars().count() > MAX_PATH_CHARS {
                return Value::Null;
            }
            paths::find(text, &folders).map_or(
                Value::Null,
                |(len, path)| json!({ "text": &text[..len], "path": path.to_string_lossy() }),
            )
        })
        .collect::<Vec<_>>();
    HttpResponse::json(200, &json!({ "found": found }))
}

fn open_path(
    request: &HttpRequest,
    endpoint: &Endpoint,
    pane_id: &str,
    api: &mut dyn SheetApi,
) -> HttpResponse {
    if let Err(refusal) = same_origin_json(request, endpoint) {
        return refusal;
    }
    let Ok(body) = serde_json::from_slice::<OpenBody>(&request.body) else {
        return HttpResponse::error(400, "形式が正しくありません。");
    };
    let folders = folders(pane_id, api);
    let Some(path) = paths::exact(&body.path, &folders) else {
        return HttpResponse::error(404, &format!("ファイルが見つかりません: {}", body.path));
    };
    match api.open(&path) {
        Ok(opened) => HttpResponse::json(
            200,
            &json!({ "name": paths::name(&path), "shown": opened == paths::Opened::Shown }),
        ),
        Err(err) => HttpResponse::error(409, &err),
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                decoded.push(byte);
                at += 3;
            }
            None => {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[derive(Debug, Deserialize)]
struct AnswerBody {
    #[serde(default)]
    answers: Vec<Answer>,
    #[serde(default)]
    note: String,
    #[serde(default)]
    note_images: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Answer {
    /// The question's key; pages from before keys send only its text.
    #[serde(default)]
    key: Option<String>,
    question: String,
    answer: String,
    /// Paths of the images pasted with the answer.
    #[serde(default)]
    images: Vec<String>,
}

fn answer(
    request: &HttpRequest,
    endpoint: &Endpoint,
    pane_id: &str,
    api: &mut dyn SheetApi,
) -> HttpResponse {
    // A JSON content type cannot be sent cross-origin without a preflight,
    // which this server never grants.
    if let Err(refusal) = same_origin_json(request, endpoint) {
        return refusal;
    }
    let Ok(body) = serde_json::from_slice::<AnswerBody>(&request.body) else {
        return HttpResponse::error(400, "回答の形式が正しくありません。");
    };
    let attached = body.answers.iter().flat_map(|answer| &answer.images);
    if let Err(refusal) = images_present(attached.chain(&body.note_images), api) {
        return refusal;
    }
    let Some(message) = answer_message(&body) else {
        return HttpResponse::error(400, "回答が空です。");
    };
    match api.deliver(pane_id, &message) {
        Ok(()) => {
            // An answered question needs no more talking over.
            for answer in &body.answers {
                let key = answer.key.as_deref().unwrap_or(&answer.question);
                api.chats().close(pane_id, key);
                api.asks().answered(pane_id, key);
            }
            HttpResponse::json(200, &json!({ "ok": true }))
        }
        Err(err) => HttpResponse::error(409, &err),
    }
}

/// Posts act on the user's agents, so they must come from the sheet itself.
fn same_origin_json(request: &HttpRequest, endpoint: &Endpoint) -> Result<(), HttpResponse> {
    if !request.content_type.starts_with("application/json") {
        return Err(HttpResponse::error(
            415,
            "answers must be posted as application/json",
        ));
    }
    same_origin(request, endpoint)
}

fn same_origin(request: &HttpRequest, endpoint: &Endpoint) -> Result<(), HttpResponse> {
    let same_origin = request
        .origin
        .as_deref()
        .is_none_or(|origin| endpoint.serves_origin(origin));
    if same_origin {
        Ok(())
    } else {
        Err(HttpResponse::error(403, "forbidden"))
    }
}

#[derive(Debug, Deserialize)]
struct TalkBody {
    /// The question's key (its text, from pages that predate keys).
    ask: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Vec<String>,
}

/// The chat about one question (`chat`): read it, add to it, stop the reply
/// being written, or discard it.
fn talk(
    request: &HttpRequest,
    endpoint: &Endpoint,
    pane_id: &str,
    action: &str,
    api: &mut dyn SheetApi,
) -> HttpResponse {
    if let Err(refusal) = same_origin_json(request, endpoint) {
        return refusal;
    }
    let Ok(body) = serde_json::from_slice::<TalkBody>(&request.body) else {
        return HttpResponse::error(400, "形式が正しくありません。");
    };
    match action {
        "chat-send" => {
            if let Err(refusal) = images_present(&body.images, api) {
                return refusal;
            }
            let text = images::append(&body.text, &body.images, MAX_ANSWER_CHARS);
            let pane = match api.pane(pane_id) {
                Ok(Some(pane)) => pane,
                Ok(None) => return HttpResponse::error(404, "このペインはもうありません。"),
                Err(err) => return HttpResponse::error(503, &err),
            };
            let tracked = track(pane_id, &pane, api);
            let Some(question) = tracked.question(&body.ask) else {
                return HttpResponse::error(409, "この質問はもうボードにありません。");
            };
            let Some(origin) = chat::Origin::of(&pane) else {
                return HttpResponse::error(
                    409,
                    "このペインのエージェントとは相談できません（Herdr が会話を把握している Claude Code・Codex・agy だけが対象です）。",
                );
            };
            if let Err(err) = api
                .chats()
                .send(pane_id, &body.ask, question, &text, &origin)
            {
                return HttpResponse::error(409, &err);
            }
        }
        "chat-stop" => api.chats().stop(pane_id, &body.ask),
        "chat-close" => api.chats().close(pane_id, &body.ask),
        _ => {}
    }
    HttpResponse::json(200, &api.chats().view(pane_id, &body.ask))
}

/// The prompt the agent receives. Each answer repeats its question, so it
/// still reads correctly if the board changed while the user was writing.
fn answer_message(body: &AnswerBody) -> Option<String> {
    let clip = |text: &str| {
        text.trim()
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .take(MAX_ANSWER_CHARS)
            .collect::<String>()
    };
    let with_images =
        |text: &str, images: &[String]| images::append(&clip(text), images, MAX_ANSWER_CHARS);
    let mut parts = body
        .answers
        .iter()
        .map(|answer| {
            (
                clip(&answer.question),
                with_images(&answer.answer, &answer.images),
            )
        })
        .filter(|(_, answer)| !answer.is_empty())
        .map(|(question, answer)| format!("■ {question}\n{answer}"))
        .collect::<Vec<_>>();
    let note = with_images(&body.note, &body.note_images);
    if !note.is_empty() {
        parts.push(format!("補足:\n{note}"));
    }
    (!parts.is_empty()).then(|| {
        images::with_hint(&format!(
            "質問シートへの回答です。\n\n{}",
            parts.join("\n\n")
        ))
    })
}

struct HerdrApi;

impl HerdrApi {
    fn request(method: Method) -> Result<Value, String> {
        ApiClient::local()
            .request_value(&Request {
                id: "sheet".into(),
                method,
            })
            .map_err(|err| format!("herdr に接続できません: {err}"))
    }
}

/// The files the pane's Codex has open, to tell a forked session from its
/// parent: Codex running in the pane keeps both open after `/fork`.
fn codex_open_files(pane_id: &str) -> Vec<PathBuf> {
    let processes = HerdrApi::request(Method::PaneProcessInfo(PaneProcessInfoParams {
        pane_id: Some(pane_id.to_string()),
    }))
    .ok()
    .and_then(|response| {
        response
            .pointer("/result/process_info/foreground_processes")
            .cloned()
    })
    .unwrap_or_default();
    let pids = processes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|process| {
            process
                .pointer("/argv/0")
                .and_then(Value::as_str)
                .is_some_and(|program| program.rsplit('/').next() == Some("codex"))
        })
        .filter_map(|process| process.get("pid").and_then(Value::as_u64))
        .map(|pid| pid.to_string())
        .collect::<Vec<_>>();
    if pids.is_empty() {
        return Vec::new();
    }
    let listed = std::process::Command::new("lsof")
        .args(["-n", "-P", "-Fn", "-p", &pids.join(",")])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(listed) = listed else {
        return Vec::new();
    };
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|name| name.ends_with(".jsonl"))
        .map(PathBuf::from)
        .collect()
}

fn error_code(response: &Value) -> Option<&str> {
    response.pointer("/error/code").and_then(Value::as_str)
}

impl SheetApi for HerdrApi {
    fn chats(&self) -> &chat::Chats {
        chat::global()
    }

    fn asks(&self) -> &asks::Asks {
        asks::global()
    }

    fn images_dir(&self) -> PathBuf {
        images::dir()
    }

    fn open(&mut self, path: &Path) -> Result<paths::Opened, String> {
        paths::open(path)
    }

    fn panes(&mut self) -> Result<Vec<Value>, String> {
        let response = Self::request(Method::PaneList(PaneListParams::default()))?;
        response
            .pointer("/result/panes")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| "ペインの一覧を取得できませんでした。".into())
    }

    fn pane(&mut self, pane_id: &str) -> Result<Option<Value>, String> {
        let response = Self::request(Method::PaneGet(PaneTarget {
            pane_id: pane_id.to_string(),
        }))?;
        let Some(mut pane) = response.pointer("/result/pane").cloned() else {
            return Ok(None);
        };
        // What Herdr was told is stale after Codex's `/fork`, and wrong when
        // a background Codex server's hook reported another pane's session:
        // the files the pane's Codex has open, or its title, tell instead.
        if pane.get("agent").and_then(Value::as_str) == Some("codex") {
            let title = pane
                .get("terminal_title_stripped")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let reported = pane
                .pointer("/agent_session/value")
                .and_then(Value::as_str)
                .filter(|_| pane.pointer("/agent_session/agent") == Some(&json!("codex")))
                .map(str::to_string);
            let open_files = || codex_open_files(pane_id);
            pane["agent_session"] =
                match self
                    .chats()
                    .codex_session(&title, reported.as_deref(), open_files)
                {
                    Some(session) => json!({
                        "agent": "codex",
                        "kind": "id",
                        "source": "herdr:codex-title",
                        "value": session,
                    }),
                    None => Value::Null,
                };
        }
        // A Claude Code background session (a `/fork` copy, or one sent to
        // the background) runs in Claude's daemon, so its hooks never tell
        // Herdr which session the pane shows; the pane's `claude attach` does.
        let unknown_claude = pane.get("agent").and_then(Value::as_str) == Some("claude")
            && pane.get("agent_session").is_none_or(Value::is_null);
        if unknown_claude {
            let processes = Self::request(Method::PaneProcessInfo(PaneProcessInfoParams {
                pane_id: Some(pane_id.to_string()),
            }))
            .ok()
            .and_then(|response| {
                response
                    .pointer("/result/process_info/foreground_processes")
                    .cloned()
            });
            let session = processes
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|processes| self.chats().claude_background_session(processes));
            if let Some(session) = session {
                pane["agent_session"] = json!({
                    "agent": "claude",
                    "kind": "id",
                    "source": "herdr:claude-job",
                    "value": session,
                });
            }
        }
        Ok(Some(pane))
    }

    fn deliver(&mut self, pane_id: &str, text: &str) -> Result<(), String> {
        let response = Self::request(Method::AgentPrompt(AgentPromptParams {
            target: pane_id.to_string(),
            text: text.to_string(),
            wait: None,
        }))?;
        let response = match error_code(&response) {
            // Herdr does not see an agent it can prompt there (for example a
            // session it cannot identify), so type the answer into the pane.
            Some("agent_not_found" | "agent_not_ready") => {
                Self::request(Method::PaneSendInput(PaneSendInputParams {
                    pane_id: pane_id.to_string(),
                    text: text.to_string(),
                    keys: vec!["Enter".into()],
                }))?
            }
            _ => response,
        };
        match error_code(&response) {
            None => Ok(()),
            Some("agent_blocked") => Err(
                "エージェントが許可待ちなどで入力を受け付けていません。ペインで対応してから送り直してください。"
                    .into(),
            ),
            Some("pane_not_found") => Err("このペインはもうありません。".into()),
            Some(code) => Err(format!("エージェントに送れませんでした（{code}）。")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeApi {
        pane: Option<Value>,
        delivered: Vec<(String, String)>,
        refuse: Option<String>,
        chats: chat::Chats,
        asks: asks::Asks,
        opened: Vec<PathBuf>,
    }

    impl Default for FakeApi {
        /// Chats that keep nothing and can reach no agent.
        fn default() -> Self {
            let nowhere = std::env::temp_dir().join("herdr-sheet-test-nowhere");
            Self {
                pane: None,
                delivered: Vec::new(),
                refuse: None,
                chats: chat::Chats::open(
                    nowhere.join("chats.json"),
                    chat::Tools {
                        claude: nowhere.join("claude"),
                        claude_home: nowhere.join("claude-home"),
                        codex: nowhere.join("codex"),
                        codex_home: nowhere.join("codex-home"),
                        agy: nowhere.join("agy"),
                        agy_home: nowhere.join("agy-home"),
                    },
                ),
                asks: asks::Asks::open(None),
                opened: Vec::new(),
            }
        }
    }

    impl SheetApi for FakeApi {
        fn chats(&self) -> &chat::Chats {
            &self.chats
        }

        fn asks(&self) -> &asks::Asks {
            &self.asks
        }

        fn images_dir(&self) -> PathBuf {
            std::env::temp_dir().join(format!("herdr-sheet-pasted-{}", std::process::id()))
        }

        fn open(&mut self, path: &Path) -> Result<paths::Opened, String> {
            self.opened.push(path.to_path_buf());
            Ok(paths::Opened::WithApp)
        }

        fn panes(&mut self) -> Result<Vec<Value>, String> {
            Ok(self.pane.clone().into_iter().collect())
        }

        fn pane(&mut self, _: &str) -> Result<Option<Value>, String> {
            Ok(self.pane.clone())
        }

        fn deliver(&mut self, pane_id: &str, text: &str) -> Result<(), String> {
            if let Some(reason) = &self.refuse {
                return Err(reason.clone());
            }
            self.delivered.push((pane_id.into(), text.into()));
            Ok(())
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint {
            port: 4100,
            secret: "0123456789abcdef0123456789abcdef".into(),
            phone_host: None,
        }
    }

    fn get(path: &str) -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            path: path.into(),
            host: "127.0.0.1:4100".into(),
            ..HttpRequest::default()
        }
    }

    fn post(path: &str, body: Value) -> HttpRequest {
        HttpRequest {
            method: "POST".into(),
            content_type: "application/json".into(),
            origin: Some("http://127.0.0.1:4100".into()),
            body: body.to_string().into_bytes(),
            ..get(path)
        }
    }

    fn body(response: &HttpResponse) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    const SHEET: &str = "/0123456789abcdef0123456789abcdef/w1:p2";

    #[test]
    fn sheet_urls_name_the_pane_and_only_for_plain_pane_ids() {
        assert_eq!(
            endpoint().url_for("w1:p2").as_deref(),
            Some("http://127.0.0.1:4100/0123456789abcdef0123456789abcdef/w1:p2")
        );
        for pane_id in ["", "w1/p2", "w1 p2", "w1?p2", "../x"] {
            assert_eq!(endpoint().url_for(pane_id), None, "{pane_id}");
        }
    }

    #[test]
    fn the_page_and_its_data_need_the_secret_and_a_loopback_host() {
        let mut api = FakeApi {
            pane: Some(json!({
                "pane_id": "w1:p2", "agent": "claude", "cwd": "/repo", "terminal_id": "t1",
                "board": {"asks": [{"kind": "decide", "text": "Q1", "detail": "## 背景"}]},
            })),
            ..FakeApi::default()
        };
        let page = respond(&get(SHEET), &endpoint(), &mut api);
        assert_eq!(
            (page.status, page.content_type),
            (200, "text/html; charset=utf-8")
        );

        let data = respond(&get(&format!("{SHEET}/data")), &endpoint(), &mut api);
        assert_eq!(data.status, 200);
        let data = body(&data);
        assert_eq!(data["board"]["asks"][0]["detail"], "## 背景");
        assert_eq!(data["pane"]["agent"], "claude");
        assert!(data["pane"].get("terminal_id").is_none());

        let wrong_secret = "/ffffffffffffffffffffffffffffffff/w1:p2/data";
        assert_eq!(
            respond(&get(wrong_secret), &endpoint(), &mut api).status,
            404
        );
        assert_eq!(respond(&get("/"), &endpoint(), &mut api).status, 404);
        let rebound = HttpRequest {
            host: "evil.example:4100".into(),
            ..get(SHEET)
        };
        assert_eq!(respond(&rebound, &endpoint(), &mut api).status, 403);

        api.pane = None;
        let gone = respond(&get(&format!("{SHEET}/data")), &endpoint(), &mut api);
        assert_eq!(gone.status, 404);
    }

    #[test]
    fn only_images_the_panes_asks_embed_are_served() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shown = dir.join("案 A.png");
        let other = dir.join("other.png");
        std::fs::write(&shown, b"png-bytes").unwrap();
        std::fs::write(&other, b"secret").unwrap();
        // The agent's path has no spaces; the query still arrives encoded.
        let shown_plain = dir.join("a.png");
        std::fs::rename(&shown, &shown_plain).unwrap();
        let mut api = FakeApi {
            pane: Some(json!({"board": {"asks": [
                {"text": "Q1", "detail": format!("![案A]({})", shown_plain.display())},
            ]}})),
            ..FakeApi::default()
        };
        let file = |path: &std::path::Path| HttpRequest {
            query: format!("path={}", path.display().to_string().replace('/', "%2F")),
            ..get(&format!("{SHEET}/file"))
        };
        let served = respond(&file(&shown_plain), &endpoint(), &mut api);
        assert_eq!((served.status, served.content_type), (200, "image/png"));
        assert_eq!(served.body, b"png-bytes");
        assert_eq!(respond(&file(&other), &endpoint(), &mut api).status, 404);
        let passwd = file(std::path::Path::new("/etc/passwd"));
        assert_eq!(respond(&passwd, &endpoint(), &mut api).status, 404);
        let missing = get(&format!("{SHEET}/file"));
        assert_eq!(respond(&missing, &endpoint(), &mut api).status, 400);
        assert_eq!(percent_decode("%E6%A1%88%20a%2Fb%zz"), "案 a/b%zz");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn answers_reach_the_pane_as_one_prompt_that_repeats_each_question() {
        let mut api = FakeApi::default();
        let response = respond(
            &post(
                &format!("{SHEET}/answer"),
                json!({"answers": [
                    {"question": "Q1 削除してよいか", "answer": "はい\n ただし backup は残す "},
                    {"question": "Q2 名前", "answer": "  "},
                ], "note": "急ぎません"}),
            ),
            &endpoint(),
            &mut api,
        );
        assert_eq!(response.status, 200, "{}", body(&response));
        assert_eq!(
            api.delivered,
            [(
                "w1:p2".to_string(),
                "質問シートへの回答です。\n\n■ Q1 削除してよいか\nはい\n ただし backup は残す\n\n補足:\n急ぎません"
                    .to_string()
            )]
        );
    }

    #[test]
    fn a_question_on_the_board_can_be_talked_over_only_with_a_session_herdr_knows() {
        let asks = json!({"asks": [{"kind": "decide", "text": "Q1"}]});
        let mut api = FakeApi {
            pane: Some(json!({"pane_id": "w1:p2", "agent": "codex", "board": asks})),
            ..FakeApi::default()
        };
        let data = body(&respond(
            &get(&format!("{SHEET}/data")),
            &endpoint(),
            &mut api,
        ));
        assert_eq!(data["chat"], json!({"available": false, "asks": []}));
        let send = |api: &mut FakeApi, ask: &str| {
            let request = post(
                &format!("{SHEET}/chat-send"),
                json!({"ask": ask, "text": "なぜ？"}),
            );
            respond(&request, &endpoint(), api)
        };
        assert_eq!(send(&mut api, "Q1").status, 409);

        api.pane = Some(json!({
            "pane_id": "w1:p2", "cwd": "/repo", "board": asks,
            "agent_session": {
                "agent": "claude", "kind": "id",
                "value": "11111111-1111-4111-8111-111111111111",
            },
        }));
        let data = body(&respond(
            &get(&format!("{SHEET}/data")),
            &endpoint(),
            &mut api,
        ));
        assert_eq!(data["chat"]["available"], true);
        assert_eq!(send(&mut api, "not on the board").status, 409);
        let cross_site = HttpRequest {
            origin: Some("http://evil.example".into()),
            ..post(
                &format!("{SHEET}/chat-send"),
                json!({"ask": "Q1", "text": "x"}),
            )
        };
        assert_eq!(respond(&cross_site, &endpoint(), &mut api).status, 403);
        assert_eq!(
            respond(&get(&format!("{SHEET}/chat-send")), &endpoint(), &mut api).status,
            405
        );

        // A chat nobody started reads as empty.
        let view = respond(
            &post(&format!("{SHEET}/chat"), json!({"ask": "Q1"})),
            &endpoint(),
            &mut api,
        );
        assert_eq!(view.status, 200);
        assert_eq!(body(&view)["messages"], json!([]));
        assert_eq!(body(&view)["running"], false);
    }

    #[test]
    fn questions_keep_their_key_when_reworded_and_stay_answerable_off_the_board() {
        let board = |asks: Value| json!({"pane_id": "w1:p2", "board": {"asks": asks}});
        let mut api = FakeApi {
            pane: Some(board(
                json!([{"kind": "decide", "text": "認証方式はどれにしますか"}]),
            )),
            ..FakeApi::default()
        };
        let data =
            |api: &mut FakeApi| body(&respond(&get(&format!("{SHEET}/data")), &endpoint(), api));
        assert_eq!(
            data(&mut api)["board"]["asks"][0]["key"],
            "認証方式はどれにしますか"
        );

        api.pane = Some(board(
            json!([{"kind": "decide", "text": "API の認証方式はどれにしますか"}]),
        ));
        let reworded = data(&mut api);
        assert_eq!(
            reworded["board"]["asks"][0]["key"],
            "認証方式はどれにしますか"
        );
        assert_eq!(
            reworded["board"]["asks"][0]["text"],
            "API の認証方式はどれにしますか"
        );

        // The agent takes it off while it works: still listed, by its key.
        api.pane = Some(board(json!([])));
        let cleared = data(&mut api);
        assert_eq!(cleared["board"]["asks"], json!([]));
        assert_eq!(cleared["left"][0]["key"], "認証方式はどれにしますか");

        let answer = post(
            &format!("{SHEET}/answer"),
            json!({"answers": [{
                "key": "認証方式はどれにしますか",
                "question": "API の認証方式はどれにしますか",
                "answer": "OAuth",
            }]}),
        );
        assert_eq!(respond(&answer, &endpoint(), &mut api).status, 200);
        assert_eq!(data(&mut api)["left"], json!([]));
    }

    #[test]
    fn pasted_images_are_served_back_and_named_in_the_answer() {
        let mut api = FakeApi::default();
        let png = b"\x89PNG\r\n\x1a\npasted".to_vec();
        let upload = |content_type: &str, body: &[u8]| HttpRequest {
            content_type: content_type.into(),
            body: body.to_vec(),
            ..post(&format!("{SHEET}/image"), json!({}))
        };
        let stored = respond(&upload("image/png", &png), &endpoint(), &mut api);
        assert_eq!(stored.status, 200, "{}", body(&stored));
        let path = body(&stored)["path"].as_str().unwrap().to_string();
        for refused in [
            upload("text/plain", &png),
            upload("image/svg+xml", b"<svg/>"),
        ] {
            assert_eq!(respond(&refused, &endpoint(), &mut api).status, 415);
        }
        let foreign = HttpRequest {
            origin: Some("http://evil.example".into()),
            ..upload("image/png", &png)
        };
        assert_eq!(respond(&foreign, &endpoint(), &mut api).status, 403);

        // Shown on the page although no ask names it.
        let file = HttpRequest {
            query: format!("path={path}"),
            ..get(&format!("{SHEET}/file"))
        };
        assert_eq!(respond(&file, &endpoint(), &mut api).body, png);

        let send = |images: Value| {
            post(
                &format!("{SHEET}/answer"),
                json!({"answers": [{"question": "Q1", "answer": "", "images": images}]}),
            )
        };
        let sent = respond(&send(json!([path])), &endpoint(), &mut api);
        assert_eq!(sent.status, 200, "{}", body(&sent));
        let message = &api.delivered[0].1;
        assert!(
            message.contains(&format!("■ Q1\n![画像]({path})\n\n（")),
            "{message}"
        );
        let elsewhere = respond(&send(json!(["/etc/passwd"])), &endpoint(), &mut api);
        assert_eq!(elsewhere.status, 409);
        assert_eq!(api.delivered.len(), 1);
        let _ = std::fs::remove_dir_all(api.images_dir());
    }

    #[test]
    fn paths_on_the_sheet_are_found_and_open_only_for_the_sheet_itself() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let movie = dir.join("a.mp4");
        std::fs::write(&movie, b"x").unwrap();
        let mut api = FakeApi {
            pane: Some(json!({ "cwd": dir })),
            ..FakeApi::default()
        };
        let full = movie.display().to_string();
        let texts = json!({"texts": [format!("{full}を確認"), "a.mp4 です", "none.mp4"]});
        let found = respond(
            &post(&format!("{SHEET}/paths"), texts),
            &endpoint(),
            &mut api,
        );
        assert_eq!(
            body(&found)["found"],
            json!([
                {"text": full, "path": full},
                {"text": "a.mp4", "path": full},
                null,
            ])
        );

        let open = |path: &str| post(&format!("{SHEET}/open"), json!({ "path": path }));
        let opened = respond(&open("a.mp4"), &endpoint(), &mut api);
        assert_eq!(body(&opened), json!({"name": "a.mp4", "shown": false}));
        assert_eq!(respond(&open("b.mp4"), &endpoint(), &mut api).status, 404);
        let foreign = HttpRequest {
            origin: Some("http://evil.example".into()),
            ..open(&full)
        };
        assert_eq!(respond(&foreign, &endpoint(), &mut api).status, 403);
        let plain = HttpRequest {
            content_type: "text/plain".into(),
            ..open(&full)
        };
        assert_eq!(respond(&plain, &endpoint(), &mut api).status, 415);
        let read = get(&format!("{SHEET}/open"));
        assert_eq!(respond(&read, &endpoint(), &mut api).status, 405);
        assert_eq!(api.opened, [movie]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_phone_reaches_the_sheets_only_by_the_tunnels_name() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-tunnel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("メモ.md");
        std::fs::write(&file, "本文").unwrap();
        let mut api = FakeApi {
            pane: Some(json!({
                "pane_id": "w1:p2",
                "label": "作業",
                "board": { "asks": [{ "text": "どちらにしますか", "kind": "decide", "detail": "長い説明" }] },
            })),
            ..FakeApi::default()
        };
        let secret = endpoint().secret;
        let with_phone = Endpoint {
            phone_host: Some("sheet.example.com".into()),
            ..endpoint()
        };
        let from_phone = |mut request: HttpRequest| {
            request.host = "sheet.example.com".into();
            request.origin = Some("https://sheet.example.com".into());
            request
        };
        let page = || from_phone(get(&format!("/{secret}/w1:p2")));
        assert_eq!(respond(&page(), &endpoint(), &mut api).status, 403);
        assert_eq!(respond(&page(), &with_phone, &mut api).status, 200);
        let guess = from_phone(get("/wrong/w1:p2"));
        assert_eq!(respond(&guess, &with_phone, &mut api).status, 404);

        let list = from_phone(get(&format!("/{secret}/list")));
        let list = body(&respond(&list, &with_phone, &mut api));
        assert_eq!(list["panes"][0]["name"], "作業");
        assert_eq!(list["panes"][0]["asks"][0]["text"], "どちらにしますか");
        assert!(list["panes"][0]["asks"][0].get("detail").is_none());
        let list_page = get(&format!("/{secret}/"));
        assert_eq!(respond(&list_page, &endpoint(), &mut api).status, 200);

        let answer = || {
            post(
                &format!("/{secret}/w1:p2/answer"),
                json!({ "answers": [{ "question": "どちらにしますか", "answer": "A" }] }),
            )
        };
        assert_eq!(
            respond(&from_phone(answer()), &with_phone, &mut api).status,
            200
        );
        for origin in ["http://sheet.example.com", "https://127.0.0.1:4100"] {
            let mut foreign = from_phone(answer());
            foreign.origin = Some(origin.into());
            assert_eq!(respond(&foreign, &with_phone, &mut api).status, 403);
        }

        let path = file.to_string_lossy();
        let mut view = from_phone(get(&format!("/{secret}/w1:p2/view")));
        view.query = format!("path={path}");
        assert_eq!(respond(&view, &with_phone, &mut api).status, 200);
        let open = post(&format!("/{secret}/w1:p2/open"), json!({ "path": path }));
        assert_eq!(
            respond(&from_phone(open), &with_phone, &mut api).status,
            403
        );
        assert!(api.opened.is_empty());

        let code = get(&format!("/{secret}/w1:p2/phone"));
        assert_eq!(respond(&code, &endpoint(), &mut api).status, 404);
        let code = body(&respond(&code, &with_phone, &mut api));
        assert_eq!(
            code["url"],
            format!("https://sheet.example.com/{secret}/w1:p2")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answers_from_other_origins_or_without_content_are_refused() {
        let mut api = FakeApi::default();
        let path = format!("{SHEET}/answer");
        let answers = json!({"answers": [{"question": "Q1", "answer": "はい"}]});

        let form = HttpRequest {
            content_type: "text/plain".into(),
            ..post(&path, answers.clone())
        };
        assert_eq!(respond(&form, &endpoint(), &mut api).status, 415);
        let foreign = HttpRequest {
            origin: Some("http://evil.example".into()),
            ..post(&path, answers.clone())
        };
        assert_eq!(respond(&foreign, &endpoint(), &mut api).status, 403);
        let empty = post(
            &path,
            json!({"answers": [{"question": "Q1", "answer": ""}]}),
        );
        assert_eq!(respond(&empty, &endpoint(), &mut api).status, 400);
        assert_eq!(respond(&get(&path), &endpoint(), &mut api).status, 405);
        assert!(api.delivered.is_empty());

        api.refuse = Some("エージェントが許可待ち".into());
        let refused = respond(&post(&path, answers), &endpoint(), &mut api);
        assert_eq!(refused.status, 409);
        assert_eq!(body(&refused)["error"], "エージェントが許可待ち");
    }

    #[test]
    fn requests_are_read_with_their_body_and_oversized_ones_are_rejected() {
        let raw = "POST /s/w1:p2/answer?x=1 HTTP/1.1\r\nHost: 127.0.0.1:4100\r\n\
                   Origin: http://127.0.0.1:4100\r\nContent-Type: Application/JSON\r\n\
                   Content-Length: 7\r\n\r\n{\"a\":1}trailing";
        let request = read_request(raw.as_bytes()).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/s/w1:p2/answer");
        assert_eq!(request.query, "x=1");
        assert_eq!(request.host, "127.0.0.1:4100");
        assert_eq!(request.content_type, "application/json");
        assert_eq!(request.body, b"{\"a\":1}");

        // A body longer than the header limit still arrives whole.
        let long = "x".repeat(MAX_HEADER_BYTES as usize * 2);
        let raw = format!(
            "POST /a HTTP/1.1\r\nContent-Length: {}\r\n\r\n{long}",
            long.len()
        );
        assert_eq!(read_request(raw.as_bytes()).unwrap().body.len(), long.len());

        for raw in [
            format!(
                "POST /a HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY_BYTES + 1
            ),
            "POST /a HTTP/1.1\r\nContent-Length: 9\r\n\r\nshort".to_string(),
            format!(
                "GET /a HTTP/1.1\r\nX: {}\r\n\r\n",
                "y".repeat(MAX_HEADER_BYTES as usize)
            ),
            "\r\n".to_string(),
        ] {
            assert!(read_request(raw.as_bytes()).is_err());
        }
    }

    #[test]
    fn the_endpoint_file_round_trips_and_bad_files_are_replaced() {
        let dir = std::env::temp_dir().join(format!("herdr-sheet-test-{}", std::process::id()));
        let path = dir.join(STATE_FILE);
        let saved = Endpoint {
            port: 4100,
            secret: new_secret(),
            phone_host: None,
        };
        assert_eq!(saved.secret.len(), 32);
        assert_ne!(saved.secret, new_secret());
        save(&path, &saved);
        assert_eq!(load(&path), Some(saved));
        std::fs::write(&path, r#"{"port":4100,"secret":"short"}"#).unwrap();
        assert_eq!(load(&path), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
