//! Starlight Streams: the Claude connector. A small MCP server (https://modelcontextprotocol.io)
//! so Claude can read the logs, see and control the pcs and run commands on this computer.
//!
//! It is off until an admin turns it on in Admin. Turning it on makes a long random secret link,
//! the link is the password: anybody with it can do everything an admin can and run any command.
//! A new link or turning it off stops the old link at once.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Write},
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

use actix_web::{
    HttpResponse, get, post,
    web::{Bytes, Data, Json, Path},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::info;

use crate::{
    api::starlight::STARLIGHT_VERSION,
    app::{
        App, AppError,
        auth::SessionToken,
        host::HostId,
        power::PowerCommand,
        user::{Admin, AuthenticatedUser, UserId},
    },
};

// -- The newest log lines (filled by main.rs init_log)

const LOG_LINES: usize = 2000;
static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// A tracing writer that keeps the newest log lines in memory
pub struct LogBuffer;

pub struct LogEntry(Vec<u8>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogEntry;

    fn make_writer(&'a self) -> Self::Writer {
        LogEntry(Vec::new())
    }
}

impl Write for LogEntry {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogEntry {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.0);
        let mut log = LOG.lock().unwrap_or_else(|err| err.into_inner());
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            log.push_back(line.to_string());
        }
        while log.len() > LOG_LINES {
            log.pop_front();
        }
    }
}

fn read_log(lines: usize, contains: Option<&str>, errors_only: bool) -> String {
    let log = LOG.lock().unwrap_or_else(|err| err.into_inner());
    let contains = contains.map(str::to_lowercase);
    let mut found = log
        .iter()
        .rev()
        .filter(|line| !errors_only || line.contains("ERROR") || line.contains("WARN"))
        .filter(|line| {
            contains
                .as_ref()
                .is_none_or(|text| line.to_lowercase().contains(text))
        })
        .take(lines)
        .map(String::as_str)
        .collect::<Vec<_>>();
    found.reverse();

    if found.is_empty() {
        "No log lines found.".to_string()
    } else {
        found.join("\n")
    }
}

// -- The secret link

const CONNECTOR_FILE: &str = "server/claude-connector.json";

#[derive(Serialize, Deserialize)]
struct Connector {
    token: String,
    /// The admin that turned it on: the connector acts as this user
    user_id: u32,
}

fn load_connector() -> Option<Connector> {
    let text = std::fs::read_to_string(CONNECTOR_FILE).ok()?;
    serde_json::from_str(&text).ok()
}

#[derive(Serialize)]
pub struct ConnectorInfo {
    enabled: bool,
    /// The path of the secret link, add it to the address of this website
    path: Option<String>,
}

fn connector_info(app: &App) -> ConnectorInfo {
    let connector = load_connector();
    ConnectorInfo {
        enabled: connector.is_some(),
        path: connector.map(|connector| {
            format!(
                "{}/api/mcp/{}",
                app.config().web_server.url_path_prefix,
                connector.token
            )
        }),
    }
}

#[get("/admin/claude-connector")]
pub async fn get_claude_connector(app: Data<App>, _admin: Admin) -> Json<ConnectorInfo> {
    Json(connector_info(&app))
}

#[derive(Deserialize)]
pub struct PostConnector {
    enabled: bool,
}

/// Turns the connector on with a new secret link, or off
#[post("/admin/claude-connector")]
pub async fn post_claude_connector(
    app: Data<App>,
    admin: Admin,
    Json(request): Json<PostConnector>,
) -> Result<Json<ConnectorInfo>, AppError> {
    if request.enabled {
        let mut bytes = [0; _];
        let token = SessionToken::new()?.encode(&mut bytes).to_string();
        let connector = Connector {
            token,
            user_id: admin.id().0,
        };
        let json = serde_json::to_string(&connector).expect("connector to json");
        std::fs::write(CONNECTOR_FILE, json)?;
        // Only readable by the server's user: the link is the password
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(CONNECTOR_FILE, std::fs::Permissions::from_mode(0o600))?;
        }
        info!("Claude connector turned on (new link)");
    } else {
        match std::fs::remove_file(CONNECTOR_FILE) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        info!("Claude connector turned off");
    }

    Ok(Json(connector_info(&app)))
}

// -- How the streams are going (web/stream/claude_report.ts reports every 5 seconds)

/// Reports older than this mean nobody is streaming that pc anymore
const STREAM_ACTIVE: Duration = Duration::from_secs(30);
const STREAM_REPORTS: usize = 12;

#[derive(Default)]
struct StreamReports {
    user: String,
    reports: VecDeque<(Instant, Value)>,
    /// A new quality from Claude, given to the browser with the answer to its next report
    set_quality: Option<Value>,
}

impl StreamReports {
    fn active(&self) -> bool {
        self.reports
            .back()
            .is_some_and(|(at, _)| at.elapsed() < STREAM_ACTIVE)
    }
}

/// The reports by pc id
static STREAMS: Mutex<BTreeMap<u32, StreamReports>> = Mutex::new(BTreeMap::new());

#[derive(Deserialize)]
pub struct PostStreamReport {
    host_id: u32,
    report: Value,
}

#[post("/host/stream-report")]
pub async fn post_stream_report(
    mut user: AuthenticatedUser,
    Json(request): Json<PostStreamReport>,
) -> Result<Json<Value>, AppError> {
    // Only for pcs of this user
    user.host(HostId(request.host_id)).await?;
    let name = user.storage_user().await?.name.clone();

    let mut streams = STREAMS.lock().unwrap_or_else(|err| err.into_inner());
    let stream = streams.entry(request.host_id).or_default();
    stream.user = name;
    stream.reports.push_back((Instant::now(), request.report));
    while stream.reports.len() > STREAM_REPORTS {
        stream.reports.pop_front();
    }

    Ok(Json(json!({ "set_quality": stream.set_quality.take() })))
}

fn stream_stats() -> String {
    let streams = STREAMS.lock().unwrap_or_else(|err| err.into_inner());
    let mut text = String::new();
    for (pc_id, stream) in streams.iter().filter(|(_, stream)| stream.active()) {
        text.push_str(&format!(
            "PC {pc_id}, streamed by {} (newest report last, one every 5 seconds; lossPercent is since the report before):\n",
            stream.user
        ));
        for (at, report) in &stream.reports {
            text.push_str(&format!("{} s ago: {report}\n", at.elapsed().as_secs()));
        }
        text.push('\n');
    }
    if text.is_empty() {
        "Nobody is streaming right now (no reports in the last 30 seconds).".to_string()
    } else {
        text
    }
}

fn stream_set_quality(args: &Value) -> Result<String, String> {
    let pc_id = pc_id(args)?.0;
    let mut change = serde_json::Map::new();
    if let Some(resolution) = args.get("resolution").and_then(Value::as_str) {
        if !["720p", "1080p", "1440p", "4k", "native"].contains(&resolution) {
            return Err("resolution must be 720p, 1080p, 1440p, 4k or native".to_string());
        }
        change.insert("videoSize".to_string(), json!(resolution));
    }
    if let Some(bitrate) = args.get("bitrate_kbps").and_then(Value::as_u64) {
        if !(500..=150_000).contains(&bitrate) {
            return Err("bitrate_kbps must be between 500 and 150000".to_string());
        }
        change.insert("bitrate".to_string(), json!(bitrate));
    }
    if let Some(fps) = args.get("fps").and_then(Value::as_u64) {
        if !(10..=240).contains(&fps) {
            return Err("fps must be between 10 and 240".to_string());
        }
        change.insert("fps".to_string(), json!(fps));
    }
    if change.is_empty() {
        return Err("give resolution, bitrate_kbps and/or fps".to_string());
    }

    let mut streams = STREAMS.lock().unwrap_or_else(|err| err.into_inner());
    // (kept until the next report: right away during a stream, else when the next stream starts)
    let stream = streams.entry(pc_id).or_default();
    stream.set_quality = Some(Value::Object(change));
    Ok(if stream.active() {
        "Sent. The browser picks it up within about 5 seconds and restarts the stream with it (the picture freezes for a moment, the game keeps running). The browser also saves it as its normal quality for the next streams, and it is the new highest quality for auto quality."
    } else {
        "Nobody is streaming this pc right now: the browser picks it up a few seconds after the next stream starts (the stream restarts once with it) and saves it as its normal quality for the streams after that."
    }
    .to_string())
}

// -- The MCP server (Streamable HTTP with plain json answers)

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Only POST is used, there is no event stream
#[get("/mcp/{token}")]
pub async fn mcp_get(_token: Path<String>) -> HttpResponse {
    HttpResponse::MethodNotAllowed()
        .insert_header(("Allow", "POST"))
        .finish()
}

#[post("/mcp/{token}")]
pub async fn mcp_post(app: Data<App>, token: Path<String>, body: Bytes) -> HttpResponse {
    let Some(connector) = load_connector().filter(|connector| connector.token == *token) else {
        return HttpResponse::NotFound().finish();
    };

    // Acts as the admin that turned it on (and only while they are still an admin)
    let user = match app
        .authenticated_user_by_id(UserId(connector.user_id))
        .await
    {
        Ok(user) => user,
        Err(_) => return HttpResponse::NotFound().finish(),
    };
    let mut admin = match Admin::try_from(user).await {
        Ok(Ok(admin)) => admin,
        _ => return HttpResponse::Forbidden().finish(),
    };

    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return HttpResponse::BadRequest().json(error_answer(Value::Null, -32700, "parse error"));
    };

    let answer = if let Value::Array(messages) = message {
        let mut answers = Vec::new();
        for message in messages {
            if let Some(answer) = handle_message(&mut admin, message).await {
                answers.push(answer);
            }
        }
        (!answers.is_empty()).then_some(Value::Array(answers))
    } else {
        handle_message(&mut admin, message).await
    };

    match answer {
        Some(answer) => HttpResponse::Ok().json(answer),
        // Only notifications (no answer)
        None => HttpResponse::Accepted().finish(),
    }
}

fn error_answer(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The answer to a request, None for notifications and answers
async fn handle_message(admin: &mut Admin, message: Value) -> Option<Value> {
    let id = message.get("id").cloned()?;
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // An answer from the client, there is nothing to answer
        return None;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|asked| PROTOCOL_VERSIONS.contains(asked))
                .unwrap_or("2025-06-18");
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "starlight-streams", "version": STARLIGHT_VERSION },
                "instructions": "Starlight Streams: a game streaming server (on a Raspberry Pi or a pc) that wakes gaming pcs and streams them to the browser. These tools read its logs, show and control the gaming pcs and run commands on the computer the server runs on (as the server's user, usually root on the Pi). Be careful with commands that change things."
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            info!("Claude connector: {name}");
            let answer = if name == "pc_screenshot" {
                pc_screenshot(admin, &args).await
            } else {
                call_tool(admin, name, &args)
                    .await
                    .map(|text| vec![json!({ "type": "text", "text": text })])
            };
            match answer {
                Ok(content) => json!({ "content": content, "isError": false }),
                Err(text) => {
                    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
                }
            }
        }
        _ => return Some(error_answer(id, -32601, "method not found")),
    };

    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tools() -> Value {
    let pc_id = json!({ "type": "integer", "description": "The pc's host_id (see pc_list)" });
    json!([
        {
            "name": "starlight_status",
            "description": "The Starlight Streams version, the gaming pcs (online or not) and the server computer's network connections.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "starlight_logs",
            "description": "The newest log lines of the Starlight Streams server (the newest last).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": { "type": "integer", "description": "How many lines (default 200, at most 2000)" },
                    "contains": { "type": "string", "description": "Only lines with this text (any case)" },
                    "errors_only": { "type": "boolean", "description": "Only errors and warnings" }
                }
            }
        },
        {
            "name": "pc_list",
            "description": "All gaming pcs with their details: id, name, address, state (null when offline or unreachable), current game, mac address.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "pc_power",
            "description": "Wake a gaming pc (wake on lan), or put it to sleep, shut it down or lock it (through the Starlight power agent on the pc).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pc_id": pc_id,
                    "action": { "type": "string", "enum": ["wake", "sleep", "shutdown", "lock"] }
                },
                "required": ["pc_id", "action"]
            }
        },
        {
            "name": "pc_notifications",
            "description": "The newest Windows notifications on a gaming pc (Discord, Steam, ...).",
            "inputSchema": {
                "type": "object",
                "properties": { "pc_id": pc_id },
                "required": ["pc_id"]
            }
        },
        {
            "name": "stream_stats",
            "description": "How the running streams are going, from the player's browser: ping (roundTripMs), fps, bitrate (videoMbps), lost packets (lossPercent), route (direct or relayed), the stream quality (resolution, bitrate in kbps, fps) and whether auto quality is on. The last minute, one report every 5 seconds.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "stream_set_quality",
            "description": "Changes the stream quality (for example a lower bitrate or resolution when the ping is high or packets get lost, or higher when the connection is good). A running stream restarts with it in a few seconds (the game keeps running); without a stream it's used when the next one starts. The browser saves it as its normal quality, so later streams start with it too.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pc_id": pc_id,
                    "resolution": { "type": "string", "enum": ["720p", "1080p", "1440p", "4k", "native"] },
                    "bitrate_kbps": { "type": "integer", "description": "500 to 150000" },
                    "fps": { "type": "integer", "description": "10 to 240" }
                },
                "required": ["pc_id"]
            }
        },
        {
            "name": "pc_screenshot",
            "description": "A picture of what a display of the gaming pc shows right now (scaled to at most 1280 pixels wide). Use it before pc_input to see where to click.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pc_id": pc_id,
                    "display": { "type": "integer", "description": "Display number, 1 is the first (default 1)" }
                },
                "required": ["pc_id"]
            }
        },
        {
            "name": "pc_input",
            "description": "Keyboard and mouse on the gaming pc, in the logged in user's session: type text, press keys (\"ctrl+shift+esc\", \"alt+f4\", \"win+d\", \"enter\"), click, move the mouse or scroll. Positions (x, y) are pixels of the pc_screenshot picture of that display. Games with anti cheat may ignore it, and it can't use the lock screen or admin (UAC) prompts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pc_id": pc_id,
                    "action": { "type": "string", "enum": ["type", "keys", "click", "move", "scroll"] },
                    "text": { "type": "string", "description": "For type" },
                    "keys": { "type": "string", "description": "For keys: names joined with +, pressed together" },
                    "display": { "type": "integer", "description": "Display number for x and y (default 1)" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean", "description": "Double click" },
                    "amount": { "type": "integer", "description": "For scroll: steps, negative scrolls down (default -3)" }
                },
                "required": ["pc_id", "action"]
            }
        },
        {
            "name": "pc_command",
            "description": "Runs a PowerShell command on the gaming pc (through the Starlight power agent) and returns its output. Runs as SYSTEM (full control of the pc), or as the logged in user with as_user (their files, settings and programs; programs it starts show on their screen). Sunshine's log and settings are in C:\\Program Files\\Sunshine\\config.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pc_id": pc_id,
                    "command": { "type": "string" },
                    "as_user": { "type": "boolean", "description": "Run as the logged in user instead of SYSTEM" },
                    "timeout_seconds": { "type": "integer", "description": "Default 30, at most 300" }
                },
                "required": ["pc_id", "command"]
            }
        },
        {
            "name": "run_command",
            "description": "Runs a shell command on the computer the Starlight Streams server runs on (bash on the Raspberry Pi, PowerShell on Windows) and returns its output. Stops after the timeout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_seconds": { "type": "integer", "description": "Default 30, at most 120" }
                },
                "required": ["command"]
            }
        }
    ])
}

async fn call_tool(admin: &mut Admin, name: &str, args: &Value) -> Result<String, String> {
    let user: &mut AuthenticatedUser = admin;

    match name {
        "starlight_status" => {
            let network = if cfg!(windows) {
                run_command("ipconfig", 20).await
            } else {
                run_command(
                    "nmcli -t -f NAME,DEVICE connection show --active 2>/dev/null; ip -brief address",
                    20,
                )
                .await
            };
            Ok(format!(
                "Starlight Streams {STARLIGHT_VERSION}\n\nGaming pcs:\n{}\n\nNetwork:\n{network}",
                pc_list(user).await?
            ))
        }
        "starlight_logs" => {
            let lines = args.get("lines").and_then(Value::as_u64).unwrap_or(200);
            let contains = args.get("contains").and_then(Value::as_str);
            let errors_only = args
                .get("errors_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(read_log(
                lines.clamp(1, LOG_LINES as u64) as usize,
                contains,
                errors_only,
            ))
        }
        "pc_list" => pc_list(user).await,
        "pc_power" => {
            let host = user
                .host(pc_id(args)?)
                .await
                .map_err(|err| err.to_string())?;
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            let command = match action {
                "wake" => None,
                "sleep" => Some(PowerCommand::Sleep),
                "shutdown" => Some(PowerCommand::Shutdown),
                "lock" => Some(PowerCommand::Lock),
                _ => return Err("action must be wake, sleep, shutdown or lock".to_string()),
            };
            match command {
                None => host.wake(user).await,
                Some(command) => host.power_command(user, command).await,
            }
            .map_err(|err| err.to_string())?;
            Ok(format!("Sent {action}."))
        }
        "pc_notifications" => {
            let host = user
                .host(pc_id(args)?)
                .await
                .map_err(|err| err.to_string())?;
            let list = host
                .clipboard(user, "GET", "/notifications", &[])
                .await
                .map_err(|err| format!("{err} (is the pc on and somebody logged in?)"))?;
            Ok(String::from_utf8_lossy(&list).to_string())
        }
        "pc_command" => {
            let host = user
                .host(pc_id(args)?)
                .await
                .map_err(|err| err.to_string())?;
            let Some(command) = args.get("command").and_then(Value::as_str) else {
                return Err("command is missing".to_string());
            };
            let as_user = args.get("as_user").and_then(Value::as_bool) == Some(true);
            let timeout = args
                .get("timeout_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 300);
            info!("Claude connector runs on the pc: {command}");
            let path = format!(
                "/{}?timeout={timeout}",
                if as_user { "run-user" } else { "run" }
            );
            let output = host
                .agent_call(
                    user,
                    "POST",
                    &path,
                    command.as_bytes(),
                    Duration::from_secs(timeout + 15),
                )
                .await
                .map_err(agent_error)?;
            Ok(String::from_utf8_lossy(&output).into_owned())
        }
        "pc_input" => {
            let host = user
                .host(pc_id(args)?)
                .await
                .map_err(|err| err.to_string())?;
            let mut request = args.clone();
            if let Some(object) = request.as_object_mut() {
                object.remove("pc_id");
                // Picture pixels to display pixels
                let display = args.get("display").and_then(Value::as_u64).unwrap_or(1);
                let displays = host.displays(user).await.unwrap_or_default();
                if let Some(display) = displays.iter().find(|d| u64::from(d.index) == display) {
                    let (width, _) = screenshot_size(display.width, display.height);
                    let scale = f64::from(display.width) / f64::from(width);
                    for name in ["x", "y"] {
                        if let Some(value) = args.get(name).and_then(Value::as_f64) {
                            object.insert(name.to_string(), json!((value * scale).round() as i64));
                        }
                    }
                }
            }
            let answer = host
                .agent_call(
                    user,
                    "POST",
                    "/input",
                    request.to_string().as_bytes(),
                    Duration::from_secs(15),
                )
                .await
                .map_err(agent_error)?;
            let answer = String::from_utf8_lossy(&answer).into_owned();
            if answer.starts_with("error") || answer.is_empty() {
                Err(if answer.is_empty() {
                    "the pc didn't answer".to_string()
                } else {
                    answer
                })
            } else {
                Ok(answer)
            }
        }
        "stream_stats" => Ok(stream_stats()),
        "stream_set_quality" => stream_set_quality(args),
        "run_command" => {
            let Some(command) = args.get("command").and_then(Value::as_str) else {
                return Err("command is missing".to_string());
            };
            let timeout = args
                .get("timeout_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 120);
            info!("Claude connector runs: {command}");
            Ok(run_command(command, timeout).await)
        }
        _ => Err(format!("unknown tool {name}")),
    }
}

/// The size of the pc's screenshots (SCREENSHOT_WIDTH in starlight-power-agent.rs)
fn screenshot_size(width: u32, height: u32) -> (u32, u32) {
    let shot_width = width.clamp(1, 1280);
    (shot_width, (height * shot_width / width.max(1)).max(1))
}

/// A failed request to the power agent on the pc, for Claude
fn agent_error(err: AppError) -> String {
    match err {
        AppError::Forbidden => "the pc's power agent refused it: nobody may be logged in, or the agent is an older version (it updates itself every few minutes)".to_string(),
        err => format!("can't reach the pc's power agent (is the pc on?): {err}"),
    }
}

async fn pc_screenshot(admin: &mut Admin, args: &Value) -> Result<Vec<Value>, String> {
    use base64::Engine;

    let user: &mut AuthenticatedUser = admin;
    let host = user
        .host(pc_id(args)?)
        .await
        .map_err(|err| err.to_string())?;
    let display = args.get("display").and_then(Value::as_u64).unwrap_or(1);
    let jpeg = host
        .agent_call(
            user,
            "GET",
            &format!("/screenshot?index={display}"),
            &[],
            Duration::from_secs(15),
        )
        .await
        .map_err(agent_error)?;
    if jpeg.is_empty() {
        return Err(format!(
            "couldn't take a screenshot of display {display} (the pc may be locked, or there is no such display)"
        ));
    }

    let displays = host.displays(user).await.unwrap_or_default();
    let mut text = format!("Display {display} of {}.", displays.len());
    if let Some(found) = displays.iter().find(|d| u64::from(d.index) == display) {
        let (width, height) = screenshot_size(found.width, found.height);
        text.push_str(&format!(
            " The display is {}x{} pixels, this picture {width}x{height}: give pc_input positions in the picture's pixels (with display {display}).",
            found.width, found.height
        ));
    }

    Ok(vec![
        json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&jpeg),
            "mimeType": "image/jpeg"
        }),
        json!({ "type": "text", "text": text }),
    ])
}

fn pc_id(args: &Value) -> Result<HostId, String> {
    args.get("pc_id")
        .and_then(Value::as_u64)
        .map(|id| HostId(id as u32))
        .ok_or_else(|| "pc_id is missing".to_string())
}

async fn pc_list(user: &mut AuthenticatedUser) -> Result<String, String> {
    let hosts = user.hosts().await.map_err(|err| err.to_string())?;
    let mut list = Vec::new();
    for mut host in hosts {
        match host.detailed_host(user).await {
            Ok(details) => list.push(serde_json::to_value(details).unwrap_or_default()),
            Err(err) => list.push(json!({ "pc_id": host.id().0, "error": err.to_string() })),
        }
    }
    if list.is_empty() {
        return Ok("No pcs added yet.".to_string());
    }
    Ok(serde_json::to_string_pretty(&list).unwrap_or_default())
}

/// The output of a shell command (stdout and stderr), the end of it when it's very long
async fn run_command(command: &str, timeout_seconds: u64) -> String {
    const MAX_OUTPUT: usize = 50_000;

    let mut process = if cfg!(windows) {
        let mut process = tokio::process::Command::new("powershell");
        process.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        process
    } else {
        let mut process = tokio::process::Command::new("bash");
        process.args(["-c", command]);
        process
    };
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output =
        match tokio::time::timeout(Duration::from_secs(timeout_seconds), process.output()).await {
            Err(_) => return format!("Stopped: still running after {timeout_seconds} seconds."),
            Ok(Err(err)) => return format!("Could not run it: {err}"),
            Ok(Ok(output)) => output,
        };

    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        text.push_str("\n[stderr]\n");
        text.push_str(&stderr);
    }
    if text.len() > MAX_OUTPUT {
        let mut start = text.len() - MAX_OUTPUT;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text = format!("[... only the last part]\n{}", &text[start..]);
    }
    let code = match output.status.code() {
        Some(code) => code.to_string(),
        None => "none (stopped by a signal)".to_string(),
    };
    let text = text.trim_end();
    if text.is_empty() {
        format!("[exit code {code}]")
    } else {
        format!("{text}\n[exit code {code}]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_buffer_keeps_newest_lines() {
        for i in 0..(LOG_LINES + 10) {
            let mut entry = LogBuffer.make_writer_for_test();
            writeln!(entry, "line {i}").expect("write log line");
        }
        let log = read_log(2, None, false);
        assert_eq!(
            log,
            format!("line {}\nline {}", LOG_LINES + 8, LOG_LINES + 9)
        );
        assert_eq!(read_log(1, Some("LINE 5"), false), "line 599");
    }

    impl LogBuffer {
        fn make_writer_for_test(&self) -> LogEntry {
            tracing_subscriber::fmt::MakeWriter::make_writer(self)
        }
    }

    #[actix_web::test]
    async fn runs_commands() {
        let out = run_command("echo hi; echo oops >&2; exit 3", 5).await;
        assert_eq!(out, "hi\n\n[stderr]\noops\n[exit code 3]");
        let out = run_command("sleep 5", 1).await;
        assert!(out.starts_with("Stopped"));
    }
}
