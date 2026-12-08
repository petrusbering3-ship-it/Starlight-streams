//! Starlight Streams power agent.
//!
//! Runs on the gaming pc: shuts it down or puts it to sleep when the Starlight Streams server
//! asks for it, and tells the server which displays the pc has.
//!
//! Usage:
//!   starlight-power-agent --token MY_SECRET [--port 47900] [--displays-file PATH]
//!   starlight-power-agent --write-displays PATH
//!
//! The agent runs as a service (session 0), where the user's displays can't be seen.
//! So a second copy runs with --write-displays in the logged in user's session and
//! writes the display list to a file that the agent serves.

// No console window, also not for the copy started when a user logs in
#![windows_subsystem = "windows"]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    thread,
    time::Duration,
};

use serde::Serialize;

const DEFAULT_PORT: u16 = 47900;

/// Set by the release build, compared with the latest release by update-pc.ps1
const STARLIGHT_VERSION: &str = match option_env!("STARLIGHT_VERSION") {
    Some(version) => version,
    None => "dev",
};
const DISPLAYS_UPDATE_INTERVAL: Duration = Duration::from_secs(15);
/// Starlight Mic: the copy in the user's session takes the microphone's sound here (local only)
const MIC_PORT: u16 = 47901;
/// Clipboard sync: the copy in the user's session reads and writes the clipboard here (local only)
const CLIPBOARD_PORT: u16 = 47902;
/// Larger text or images are not synced
const CLIPBOARD_MAX_BYTES: usize = 20_000_000;

#[cfg(windows)]
fn default_displays_file() -> PathBuf {
    let program_data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    PathBuf::from(program_data)
        .join("Starlight")
        .join("displays.json")
}

/// Linux and others: next to the other system data
#[cfg(not(windows))]
fn default_displays_file() -> PathBuf {
    PathBuf::from("/var/lib/starlight/displays.json")
}

/// Written next to displays.json by the copy running in the user's session
fn activity_file(displays_file: &std::path::Path) -> PathBuf {
    displays_file.with_file_name("activity.json")
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .unwrap_or_default()
}

/// Seconds since the mouse or keyboard was last used at the pc, if the user session reported it recently
fn idle_seconds(displays_file: &std::path::Path) -> Option<u64> {
    let path = activity_file(displays_file);
    let fresh = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(60));
    if !fresh {
        return None;
    }
    let last_input: u64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    Some(unix_now().saturating_sub(last_input))
}

fn usage() -> ! {
    eprintln!(
        "Usage: starlight-power-agent --token MY_SECRET [--port 47900] [--displays-file PATH]\n       starlight-power-agent --write-displays PATH"
    );
    std::process::exit(1);
}

fn main() {
    let mut token = None;
    let mut port = DEFAULT_PORT;
    let mut displays_file = default_displays_file();
    let mut write_displays = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--token" => token = args.next(),
            "--port" => {
                port = args
                    .next()
                    .and_then(|port| port.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--displays-file" => displays_file = args.next().unwrap_or_else(|| usage()).into(),
            "--write-displays" => {
                write_displays = Some(PathBuf::from(args.next().unwrap_or_else(|| usage())))
            }
            _ => usage(),
        }
    }

    if let Some(path) = write_displays {
        write_displays_forever(&path);
    }

    let Some(token) = token.filter(|token| !token.is_empty()) else {
        usage();
    };

    // The auto update (update-pc.ps1) compares this with the latest release
    if STARLIGHT_VERSION != "dev"
        && let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
    {
        let _ = std::fs::write(dir.join("version.txt"), STARLIGHT_VERSION);

        // Sets up (or moves older installs to) the auto update every 5 minutes
        let script = dir.join("update-pc.ps1");
        if cfg!(windows) && script.exists() {
            let _ = Command::new("powershell")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&script)
                .arg("-RegisterAutoUpdate")
                .spawn();
        }
    }

    let listener = TcpListener::bind(("0.0.0.0", port)).expect("failed to bind port");
    println!("Starlight power agent listening on port {port}");

    // Keeps the display helper in the user's session running (displays, activity, screenshots)
    {
        let displays_file = displays_file.clone();
        thread::spawn(move || {
            loop {
                ensure_helper(&displays_file);
                thread::sleep(Duration::from_secs(20));
            }
        });
    }

    // Each request on its own thread: one slow or stuck connection must not hold up the others
    // (the display overview asks for several screenshots at once)
    let token = std::sync::Arc::new(token);
    let displays_file = std::sync::Arc::new(displays_file);
    for stream in listener.incoming().flatten() {
        let token = token.clone();
        let displays_file = displays_file.clone();
        thread::spawn(move || {
            if let Err(err) = handle(stream, &token, &displays_file) {
                eprintln!("Request failed: {err}");
            }
        });
    }
}

fn handle(mut stream: TcpStream, token: &str, displays_file: &PathBuf) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;

    let mut authorization = String::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_string();
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }

    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));

    if method == "GET" && path == "/" {
        return respond(&mut stream, "200 OK", "Starlight power agent is running");
    }

    let authorized = constant_time_eq(
        authorization.as_bytes(),
        format!("Bearer {token}").as_bytes(),
    );

    // Clipboard sync. The copy in the user's session does it (the clipboard belongs to the session):
    //   GET /clipboard           the text          POST /clipboard        sets the text (body)
    //   GET /clipboard/image     the image (png)   POST /clipboard/image  sets the image (png body)
    //   GET /clipboard/state     "<number that changes with every copy> <text|image|other>"
    //   GET /notifications       the pc's newest notifications (json)
    let command = match (method, path) {
        ("GET", "/clipboard") => Some(b'G'),
        ("POST", "/clipboard") => Some(b'S'),
        ("GET", "/clipboard/image") => Some(b'g'),
        ("POST", "/clipboard/image") => Some(b's'),
        ("GET", "/clipboard/state") => Some(b'N'),
        ("GET", "/notifications") => Some(b'T'),
        _ => None,
    };
    if let Some(command) = command {
        if !authorized {
            return respond(&mut stream, "401 Unauthorized", "");
        }
        if content_length > CLIPBOARD_MAX_BYTES {
            return respond(&mut stream, "413 Payload Too Large", "");
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body)?;
        ensure_helper(displays_file);
        let Ok(mut helper) = TcpStream::connect(("127.0.0.1", CLIPBOARD_PORT)) else {
            return respond(&mut stream, "503 Service Unavailable", "");
        };
        helper.set_read_timeout(Some(Duration::from_secs(5)))?;
        helper.write_all(&[command])?;
        helper.write_all(&body)?;
        helper.shutdown(std::net::Shutdown::Write)?;
        let mut answer = Vec::new();
        helper.read_to_end(&mut answer)?;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            answer.len()
        )?;
        return stream.write_all(&answer);
    }

    // Starlight Mic: the browser's microphone, raw sound until the connection closes. The copy in the
    // user's session plays it (it can use the user's audio devices)
    if method == "POST" && path == "/mic" {
        if !authorized {
            return respond(&mut stream, "401 Unauthorized", "");
        }
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        ensure_helper(displays_file);
        let mut helper = None;
        for _ in 0..30 {
            if let Ok(connection) = TcpStream::connect(("127.0.0.1", MIC_PORT)) {
                helper = Some(connection);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let Some(mut helper) = helper else {
            return respond(
                &mut stream,
                "503 Service Unavailable",
                "the microphone helper isn't running",
            );
        };
        let _ = helper.set_nodelay(true);
        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
        // (the reader may already hold the first sound after the headers)
        std::io::copy(&mut reader, &mut helper)?;
        return Ok(());
    }

    if method == "GET"
        && let Some(index) = path.strip_prefix("/thumbnail?index=")
    {
        if !authorized {
            return respond(&mut stream, "401 Unauthorized", "");
        }
        // Tells the copy in the user's session to take screenshots for a few seconds. The time is
        // written in the file: re-writing an empty file doesn't always change its modified time
        let _ = std::fs::write(
            thumbnails_request_file(displays_file),
            unix_now().to_string(),
        );
        // ... and makes sure that copy is running
        ensure_helper(displays_file);

        let index: u32 = index.parse().unwrap_or(0);
        // Which display is wanted: only those are captured (one for the second screen window,
        // all of them for the overview)
        let _ = std::fs::write(
            thumbnail_request_file(displays_file, index),
            unix_now().to_string(),
        );
        let file = thumbnail_file(displays_file, index);
        return match std::fs::read(&file) {
            Ok(jpeg) if is_fresh(&file, Duration::from_secs(10)) => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    jpeg.len()
                )?;
                stream.write_all(&jpeg)
            }
            _ => respond(&mut stream, "404 Not Found", ""),
        };
    }

    match (method, path) {
        ("GET", "/displays" | "/session")
        | ("POST", "/shutdown" | "/auto-shutdown" | "/sleep" | "/lock" | "/update")
            if !authorized =>
        {
            respond(&mut stream, "401 Unauthorized", "")
        }
        ("GET", "/displays") => {
            // Written by the copy running in the user's session; empty if nobody is logged in
            let displays = std::fs::read_to_string(displays_file).unwrap_or_else(|_| "[]".into());
            respond(&mut stream, "200 OK", &displays)
        }
        ("GET", "/session") => {
            let (logged_in, locked) = session_state();
            let idle = idle_seconds(displays_file)
                .map(|idle| idle.to_string())
                .unwrap_or_else(|| "null".into());
            respond(
                &mut stream,
                "200 OK",
                &format!(
                    "{{\"logged_in\":{logged_in},\"locked\":{locked},\"idle_seconds\":{idle}}}"
                ),
            )
        }
        ("POST", "/lock") => {
            // The installer's "Starlight Lock" task locks the pc in the user's session
            #[cfg(windows)]
            if let Err(err) = Command::new("schtasks")
                .args(["/run", "/tn", "Starlight Lock"])
                .status()
            {
                eprintln!("Failed to lock: {err}");
            }
            // Linux: every desktop session (GNOME, KDE, ... through logind)
            #[cfg(not(windows))]
            if let Err(err) = Command::new("loginctl").arg("lock-sessions").status() {
                eprintln!("Failed to lock: {err}");
            }
            respond(&mut stream, "200 OK", "locked")
        }
        ("POST", "/update") => {
            // update-pc.ps1 as its own scheduled task: it stops and replaces this program
            #[cfg(windows)]
            if let Err(err) = Command::new("schtasks")
                .args(["/run", "/tn", "Starlight Power Agent Auto Update"])
                .status()
            {
                eprintln!("Failed to start the update: {err}");
            }
            // Linux: the installer's update service (update.sh), it replaces this program
            #[cfg(not(windows))]
            if let Err(err) = Command::new("systemctl")
                .args([
                    "start",
                    "--no-block",
                    "starlight-power-agent-update.service",
                ])
                .status()
            {
                eprintln!("Failed to start the update: {err}");
            }
            respond(&mut stream, "200 OK", "updating")
        }
        ("POST", "/sleep") => {
            respond(&mut stream, "200 OK", "going to sleep")?;
            println!("Sleep requested");
            thread::sleep(Duration::from_secs(1));
            sleep_pc();
            Ok(())
        }
        ("POST", "/shutdown" | "/auto-shutdown") => {
            respond(&mut stream, "200 OK", "shutting down")?;
            println!("Shutdown requested, turning off the pc...");
            thread::sleep(Duration::from_secs(1));
            // auto-shutdown shows a warning first, so somebody sitting at the pc can cancel it
            shutdown(path == "/auto-shutdown");
            Ok(())
        }
        _ => respond(&mut stream, "404 Not Found", ""),
    }
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn shutdown(warning: bool) {
    #[cfg(windows)]
    let result = if warning {
        Command::new("shutdown")
            .args([
                "/s",
                "/t",
                "120",
                "/c",
                "Starlight Streams: nobody is streaming, the pc turns off in 2 minutes. Run 'shutdown /a' to cancel.",
            ])
            .status()
    } else {
        Command::new("shutdown").args(["/s", "/t", "5"]).status()
    };
    #[cfg(target_os = "macos")]
    let result = Command::new("shutdown")
        .args(["-h", if warning { "+2" } else { "+1" }])
        .status();
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = if warning {
        Command::new("shutdown").args(["-P", "+2"]).status()
    } else {
        Command::new("systemctl").arg("poweroff").status()
    };

    if let Err(err) = result {
        eprintln!("Failed to shut down: {err}");
    }
}

// -- Session

/// (somebody is logged in, the lock screen is shown) for the session on the pc's screen
#[cfg(windows)]
fn session_state() -> (bool, bool) {
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_SESSIONSTATE_LOCK, WTSFreeMemory,
        WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };

    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            return (false, false);
        }

        let mut buffer = std::ptr::null_mut();
        let mut size = 0;
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        ) == 0
            || buffer.is_null()
        {
            return (false, false);
        }

        let info = &*(buffer as *const WTSINFOEXW);
        let result = if info.Level == 1 {
            let level1 = &info.Data.WTSInfoExLevel1;
            let logged_in = level1.UserName[0] != 0;
            let locked = logged_in && level1.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK;
            (logged_in, locked)
        } else {
            (false, false)
        };
        WTSFreeMemory(buffer as _);
        result
    }
}

#[cfg(not(windows))]
fn session_state() -> (bool, bool) {
    (true, false)
}

// -- Sleep

#[cfg(windows)]
fn sleep_pc() {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, LUID},
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        System::{
            Power::SetSuspendState,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    // Going to sleep needs the shutdown privilege enabled in our token
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) != 0
        {
            let name: Vec<u16> = "SeShutdownPrivilege\0".encode_utf16().collect();
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) != 0 {
                let privileges = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                AdjustTokenPrivileges(
                    token,
                    0,
                    &privileges,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
            CloseHandle(token);
        }

        // Sleep (not hibernate), so the pc wakes up in a few seconds
        if !SetSuspendState(false, false, false) {
            eprintln!("Failed to go to sleep");
        }
    }
}

#[cfg(not(windows))]
fn sleep_pc() {
    if let Err(err) = Command::new("systemctl").arg("suspend").status() {
        eprintln!("Failed to go to sleep: {err}");
    }
}

// -- Displays

#[derive(Serialize)]
struct Display {
    /// 1 based, in the order Sunshine switches with Ctrl+Alt+Shift+F1, F2, ...
    index: u32,
    name: String,
    width: u32,
    height: u32,
    refresh_rate: u32,
    primary: bool,
    /// Position on the desktop, as in the Windows display settings
    x: i32,
    y: i32,
}

fn write_displays_forever(path: &PathBuf) -> ! {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Real pixels for the screenshots, also on displays with scaling
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // Only one copy per session (the logon task and the agent may both start one)
    if !single_helper_instance() {
        std::process::exit(0);
    }

    #[cfg(windows)]
    thread::spawn(mic::serve);
    #[cfg(windows)]
    thread::spawn(clipboard::serve);

    let activity = activity_file(path);
    let heartbeat = helper_heartbeat_file(path);
    let mut last = String::new();
    let mut last_update: Option<std::time::Instant> = None;
    loop {
        if last_update.is_none_or(|time| time.elapsed() >= DISPLAYS_UPDATE_INTERVAL) {
            last_update = Some(std::time::Instant::now());
            let _ = std::fs::write(&heartbeat, unix_now().to_string());

            let json = serde_json::to_string(&list_displays()).unwrap_or_else(|_| "[]".into());
            if json != last && std::fs::write(path, &json).is_ok() {
                last = json;
            }
            // When the mouse or keyboard was last used, so auto-off can tell somebody is at the pc
            if let Some(idle) = user_idle_time() {
                let last_input = unix_now().saturating_sub(idle.as_secs());
                let _ = std::fs::write(&activity, last_input.to_string());
            }
        }

        // Screenshots only while somebody has the display overview open in a stream
        if thumbnails_requested(&thumbnails_request_file(path)) {
            let started = std::time::Instant::now();
            let displays = list_displays();
            // Only the displays somebody asked for (an older agent only writes the general request:
            // then all of them)
            let wanted: Vec<bool> = displays
                .iter()
                .map(|display| thumbnails_requested(&thumbnail_request_file(path, display.index)))
                .collect();
            let any_wanted = wanted.iter().any(|wanted| *wanted);
            for (display, wanted) in displays.iter().zip(wanted) {
                if any_wanted && !wanted {
                    continue;
                }
                if let Some(jpeg) = capture_display(display) {
                    let file = thumbnail_file(path, display.index);
                    let temporary = file.with_extension("tmp");
                    if std::fs::write(&temporary, jpeg).is_ok() {
                        let _ = std::fs::rename(&temporary, &file);
                    }
                }
            }
            // The interval counts from the start of the round, so slow captures don't add up
            thread::sleep(THUMBNAILS_INTERVAL.saturating_sub(started.elapsed()));
        } else {
            // Checks often, so the first screenshots are ready right after the overview opens
            thread::sleep(Duration::from_millis(100));
        }
    }
}

// -- Display overview screenshots

/// Screenshots are taken this often while the overview is open
const THUMBNAILS_INTERVAL: Duration = Duration::from_millis(1000);
/// The overview asks for screenshots at least this often while it's open
const THUMBNAILS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Touched by the agent while the overview is open, read by the copy in the user's session
fn thumbnails_request_file(displays_file: &std::path::Path) -> PathBuf {
    displays_file.with_file_name("thumbnails-request")
}

/// Written by the copy in the user's session while it runs
fn helper_heartbeat_file(displays_file: &std::path::Path) -> PathBuf {
    displays_file.with_file_name("helper-alive")
}

/// The helper writes its heartbeat this often (with the displays); older than this, it's not running
const HELPER_STALE: Duration = Duration::from_secs(45);

fn helper_alive(displays_file: &std::path::Path) -> bool {
    std::fs::read_to_string(helper_heartbeat_file(displays_file))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .is_some_and(|alive| unix_now().saturating_sub(alive) < HELPER_STALE.as_secs())
}

/// Starts the copy in the user's session when it isn't running (e.g. after an auto update, the
/// logon task only starts it at the next logon). At most every 30 s.
fn ensure_helper(displays_file: &std::path::Path) {
    static LAST_TRY: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

    if helper_alive(displays_file) || !session_state().0 {
        return;
    }
    {
        let Ok(mut last_try) = LAST_TRY.lock() else {
            return;
        };
        if last_try.is_some_and(|time| time.elapsed() < Duration::from_secs(30)) {
            return;
        }
        *last_try = Some(std::time::Instant::now());
    }
    if !start_helper_in_user_session(displays_file) {
        eprintln!("Couldn't start the display helper in the user's session");
    }
}

/// Runs "starlight-power-agent --write-displays PATH" as the user on the pc's screen
#[cfg(windows)]
fn start_helper_in_user_session(displays_file: &std::path::Path) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                PROCESS_INFORMATION, STARTUPINFOW,
            },
        },
    };

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let command = format!(
        "\"{}\" --write-displays \"{}\"",
        exe.display(),
        displays_file.display()
    );
    let mut command: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();

    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            return false;
        }
        let mut token: HANDLE = std::ptr::null_mut();
        if WTSQueryUserToken(session, &mut token) == 0 {
            return false;
        }

        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = desktop.as_mut_ptr();
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();

        // The user's own settings (their folders: LOCALAPPDATA, ...), not this service's
        let mut environment: *mut std::ffi::c_void = std::ptr::null_mut();
        let has_environment = CreateEnvironmentBlock(&mut environment, token, 0) != 0;

        let started = CreateProcessAsUserW(
            token,
            std::ptr::null(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            if has_environment {
                environment
            } else {
                std::ptr::null()
            },
            std::ptr::null(),
            &startup,
            &mut process,
        ) != 0;

        if has_environment {
            DestroyEnvironmentBlock(environment);
        }
        if started {
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
        }
        CloseHandle(token);
        started
    }
}

#[cfg(not(windows))]
fn start_helper_in_user_session(_displays_file: &std::path::Path) -> bool {
    false
}

/// false when another helper already runs in this session
#[cfg(windows)]
fn single_helper_instance() -> bool {
    use windows_sys::Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    };

    let name: Vec<u16> = "Local\\StarlightDisplayHelper"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        // Kept open (leaked) for as long as this process runs
        let mutex = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        !mutex.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

#[cfg(not(windows))]
fn single_helper_instance() -> bool {
    true
}

/// Written when a screenshot of this display is asked for
fn thumbnail_request_file(displays_file: &std::path::Path, index: u32) -> PathBuf {
    displays_file.with_file_name(format!("thumbnail-request-{index}"))
}

fn thumbnail_file(displays_file: &std::path::Path, index: u32) -> PathBuf {
    displays_file.with_file_name(format!("thumbnail-{index}.jpg"))
}

/// Whether somebody asked for screenshots in the last few seconds (the time is in the file;
/// older agents wrote an empty file, then its modified time counts)
fn thumbnails_requested(path: &std::path::Path) -> bool {
    match std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
    {
        Some(requested) => {
            unix_now().saturating_sub(requested) < THUMBNAILS_REQUEST_TIMEOUT.as_secs()
        }
        None => is_fresh(path, THUMBNAILS_REQUEST_TIMEOUT),
    }
}

fn is_fresh(path: &std::path::Path, max_age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < max_age)
}

/// A small jpeg of what the display shows right now
#[cfg(windows)]
fn capture_display(display: &Display) -> Option<Vec<u8>> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HALFTONE, ReleaseDC, SRCCOPY,
        SelectObject, SetStretchBltMode, StretchBlt,
    };

    const THUMBNAIL_WIDTH: i32 = 384;

    let (width, height) = (display.width as i32, display.height as i32);
    if width <= 0 || height <= 0 {
        return None;
    }
    let thumbnail_width = THUMBNAIL_WIDTH.min(width);
    let thumbnail_height = (height * thumbnail_width / width).max(1);

    let mut pixels = vec![0u8; (thumbnail_width * thumbnail_height * 4) as usize];
    unsafe {
        // The whole desktop: display positions are relative to the primary display
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return None;
        }
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, thumbnail_width, thumbnail_height);
        let old = SelectObject(memory, bitmap);
        SetStretchBltMode(memory, HALFTONE);

        let copied = StretchBlt(
            memory,
            0,
            0,
            thumbnail_width,
            thumbnail_height,
            screen,
            display.x,
            display.y,
            width,
            height,
            // No CAPTUREBLT: it's slow and makes the mouse flicker (the desktop is composed anyway)
            SRCCOPY,
        ) != 0;

        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: thumbnail_width,
            // Negative: rows from top to bottom
            biHeight: -thumbnail_height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let lines = if copied {
            GetDIBits(
                memory,
                bitmap,
                0,
                thumbnail_height as u32,
                pixels.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(memory, old);
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);

        if lines == 0 {
            return None;
        }
    }

    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 70)
        .encode(
            &pixels,
            thumbnail_width as u16,
            thumbnail_height as u16,
            jpeg_encoder::ColorType::Bgra,
        )
        .ok()?;
    Some(jpeg)
}

#[cfg(not(windows))]
fn capture_display(_display: &Display) -> Option<Vec<u8>> {
    None
}

#[cfg(windows)]
fn user_idle_time() -> Option<Duration> {
    use windows_sys::Win32::{
        System::SystemInformation::GetTickCount,
        UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    };

    unsafe {
        let mut info = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut info) == 0 {
            return None;
        }
        Some(Duration::from_millis(
            GetTickCount().wrapping_sub(info.dwTime) as u64,
        ))
    }
}

#[cfg(not(windows))]
fn user_idle_time() -> Option<Duration> {
    None
}

#[cfg(windows)]
fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

/// Monitor names ("DELL U2723QE") by gdi device name ("\\.\DISPLAY1")
#[cfg(windows)]
fn monitor_names() -> std::collections::HashMap<String, String> {
    use windows_sys::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
    };

    let mut names = std::collections::HashMap::new();

    unsafe {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) != 0
        {
            return names;
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        ) != 0
        {
            return names;
        }

        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;

            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = path.targetInfo.adapterId;
            target.header.id = path.targetInfo.id;

            if DisplayConfigGetDeviceInfo(&mut source.header) == 0
                && DisplayConfigGetDeviceInfo(&mut target.header) == 0
            {
                let name = wide_to_string(&target.monitorFriendlyDeviceName);
                if !name.is_empty() {
                    names.insert(wide_to_string(&source.viewGdiDeviceName), name);
                }
            }
        }
    }

    names
}

#[cfg(windows)]
fn list_displays() -> Vec<Display> {
    use windows_sys::Win32::Graphics::Gdi::{
        DEVMODEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW, EnumDisplaySettingsW,
    };

    let names = monitor_names();
    let mut displays = Vec::new();

    // Same order as Sunshine: adapters and their outputs that are part of the desktop
    let mut device_index = 0;
    loop {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), device_index, &mut device, 0) } == 0 {
            break;
        }
        device_index += 1;

        if device.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP == 0 {
            continue;
        }

        let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
        mode.dmSize = size_of::<DEVMODEW>() as u16;
        if unsafe {
            EnumDisplaySettingsW(device.DeviceName.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
        } == 0
        {
            continue;
        }

        let gdi_name = wide_to_string(&device.DeviceName);
        let name = names
            .get(&gdi_name)
            .cloned()
            .unwrap_or_else(|| wide_to_string(&device.DeviceString));

        displays.push(Display {
            index: displays.len() as u32 + 1,
            name,
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            refresh_rate: mode.dmDisplayFrequency,
            primary: device.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0,
            x: unsafe { mode.Anonymous1.Anonymous2.dmPosition.x },
            y: unsafe { mode.Anonymous1.Anonymous2.dmPosition.y },
        });
    }

    displays
}

#[cfg(not(windows))]
fn list_displays() -> Vec<Display> {
    Vec::new()
}

// -- Starlight Mic

/// Plays the browser's microphone (16 bit, 48 kHz, mono) into VB-Audio's "CABLE Input". Windows shows
/// the other end, "CABLE Output", as a microphone (renamed "Starlight Mic" by update-pc.ps1). At most
/// 60 ms is kept waiting, so the delay can't grow.
#[cfg(windows)]
mod mic {
    use std::{
        collections::VecDeque,
        io::Read,
        net::TcpListener,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    const RATE: f64 = 48_000.0;
    const MAX_WAITING: usize = 2_880; // 60 ms
    const KEEP_WAITING: usize = 960; // 20 ms after dropping

    type Samples = Arc<Mutex<VecDeque<f32>>>;

    pub fn serve() {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", super::MIC_PORT)) else {
            return;
        };
        let samples: Samples = Arc::new(Mutex::new(VecDeque::new()));
        // Started with the first connection, then kept (it plays silence in between)
        let mut output: Option<cpal::Stream> = None;

        for mut connection in listener.incoming().flatten() {
            if output.is_none() {
                output = start_output(samples.clone());
                if output.is_none() {
                    eprintln!("Starlight Mic: VB-Audio Virtual Cable (\"CABLE Input\") not found");
                }
            }
            // A browser that's gone sends nothing: let the next one in
            let _ = connection.set_read_timeout(Some(Duration::from_secs(3)));
            let mut bytes = [0u8; 4096];
            let mut odd: Option<u8> = None;
            while let Ok(read) = connection.read(&mut bytes) {
                if read == 0 {
                    break;
                }
                let Ok(mut waiting) = samples.lock() else {
                    return;
                };
                let mut data = bytes[..read].iter().copied();
                if let Some(low) = odd.take()
                    && let Some(high) = data.next()
                {
                    waiting.push_back(i16::from_le_bytes([low, high]) as f32 / 32768.0);
                }
                while let Some(low) = data.next() {
                    match data.next() {
                        Some(high) => {
                            waiting.push_back(i16::from_le_bytes([low, high]) as f32 / 32768.0)
                        }
                        None => odd = Some(low),
                    }
                }
                if waiting.len() > MAX_WAITING {
                    let extra = waiting.len() - KEEP_WAITING;
                    waiting.drain(..extra);
                }
            }
            if let Ok(mut waiting) = samples.lock() {
                waiting.clear();
            }
        }
    }

    fn start_output(samples: Samples) -> Option<cpal::Stream> {
        let host = cpal::default_host();
        // Only the cable: never the speakers
        let device = host.output_devices().ok()?.find(|device| {
            device
                .name()
                .map(|name| name.starts_with("CABLE Input") || name.contains("Starlight Mic Input"))
                .unwrap_or(false)
        })?;
        let config = device.default_output_config().ok()?;
        let channels = config.channels() as usize;
        let step = RATE / config.sample_rate().0 as f64;
        let stream_config: cpal::StreamConfig = config.clone().into();

        // 48 kHz in, the device's rate out (usually 48 kHz too: then one by one)
        let mut position = 0.0f64;
        let mut current = 0.0f32;
        let mut next_sample = move || {
            position += step;
            if let Ok(mut waiting) = samples.lock() {
                while position >= 1.0 {
                    position -= 1.0;
                    current = waiting.pop_front().unwrap_or(0.0);
                }
            }
            current
        };

        let error = |err| eprintln!("Starlight Mic: {err}");
        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &stream_config,
                move |out: &mut [f32], _| {
                    for frame in out.chunks_mut(channels) {
                        let sample = next_sample();
                        frame.fill(sample);
                    }
                },
                error,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_output_stream(
                &stream_config,
                move |out: &mut [i16], _| {
                    for frame in out.chunks_mut(channels) {
                        let sample = (next_sample() * 32767.0) as i16;
                        frame.fill(sample);
                    }
                },
                error,
                None,
            ),
            _ => return None,
        }
        .ok()?;
        stream.play().ok()?;
        Some(stream)
    }
}

// -- Clipboard sync

/// The clipboard of the user's session, for the stream's clipboard sync: text ("G" read, "S" set),
/// images as png ("g" read, "s" set), and "N": what's on it now (cheap, read every 1.5 s).
/// "T": the pc's newest notifications (see `notifications`)
#[cfg(windows)]
mod clipboard {
    use std::{
        borrow::Cow,
        io::{Cursor, Read, Write},
        net::TcpListener,
        time::Duration,
    };

    use windows_sys::Win32::System::DataExchange::{
        GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    };

    const CF_UNICODETEXT: u32 = 13;
    const CF_DIB: u32 = 8;

    /// "<number that changes with every copy> <text|image|other>"
    fn state() -> String {
        unsafe {
            // text first: Excel and Word cells come with a picture of them too
            let kind = if IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 {
                "text"
            } else if IsClipboardFormatAvailable(CF_DIB) != 0 {
                "image"
            } else {
                "other"
            };
            format!("{} {kind}", GetClipboardSequenceNumber())
        }
    }

    fn to_png(image: &arboard::ImageData) -> Option<Vec<u8>> {
        let rgba = image::RgbaImage::from_raw(
            image.width as u32,
            image.height as u32,
            image.bytes.to_vec(),
        )?;
        let mut png = Cursor::new(Vec::new());
        rgba.write_to(&mut png, image::ImageFormat::Png).ok()?;
        Some(png.into_inner())
    }

    fn from_png(png: &[u8]) -> Option<arboard::ImageData<'static>> {
        let rgba = image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .ok()?
            .to_rgba8();
        Some(arboard::ImageData {
            width: rgba.width() as usize,
            height: rgba.height() as usize,
            bytes: Cow::Owned(rgba.into_raw()),
        })
    }

    pub fn serve() {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", super::CLIPBOARD_PORT)) else {
            return;
        };
        for mut connection in listener.incoming().flatten() {
            let _ = connection.set_read_timeout(Some(Duration::from_secs(3)));
            let mut request = Vec::new();
            if Read::by_ref(&mut connection)
                .take(super::CLIPBOARD_MAX_BYTES as u64 + 1)
                .read_to_end(&mut request)
                .is_err()
            {
                continue;
            }
            if request.first() == Some(&b'T') {
                let _ = connection.write_all(super::notifications::latest().as_bytes());
                continue;
            }
            let Ok(mut clipboard) = arboard::Clipboard::new() else {
                continue;
            };
            match request.split_first() {
                Some((b'G', _)) => {
                    let text = clipboard.get_text().unwrap_or_default();
                    let _ = connection.write_all(text.as_bytes());
                }
                Some((b'S', text)) => {
                    let _ = clipboard.set_text(String::from_utf8_lossy(text).into_owned());
                }
                Some((b'N', _)) => {
                    let _ = connection.write_all(state().as_bytes());
                }
                Some((b'g', _)) => {
                    if let Some(png) = clipboard.get_image().ok().and_then(|image| to_png(&image)) {
                        let _ = connection.write_all(&png);
                    }
                }
                Some((b's', png)) => {
                    if let Some(image) = from_png(png) {
                        let _ = clipboard.set_image(image);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The pc's notifications (Discord, Steam, ...) for the browser: the newest ones in Windows' own
/// notification list. Read from the file Windows keeps them in, so no permission is needed, and
/// notifications hidden during a fullscreen game are there too.
/// JSON: [{"id": 12, "app": "Discord", "title": "...", "body": "..."}], newest first
#[cfg(windows)]
mod notifications {
    use std::time::Duration;

    use rusqlite::{Connection, OpenFlags, types::ValueRef};

    /// The list, or {"error": "..."} (open /api/host/notifications?host_id=1 to see it)
    pub fn latest() -> String {
        read().unwrap_or_else(|error| serde_json::json!({ "error": error }).to_string())
    }

    fn read() -> Result<String, String> {
        // (the user's own: the helper is started with the user's environment)
        let local = std::env::var_os("LOCALAPPDATA").ok_or("no LOCALAPPDATA")?;
        let path =
            std::path::Path::new(&local).join(r"Microsoft\Windows\Notifications\wpndatabase.db");
        // (not read only: Windows keeps it in WAL mode, which readers may need to write to)
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| format!("{}: {error}", path.display()))?;
        db.busy_timeout(Duration::from_millis(500))
            .map_err(|error| error.to_string())?;
        let mut query = db
            .prepare(
                "SELECT n.Id, h.PrimaryId, n.Payload FROM Notification n \
                 JOIN NotificationHandler h ON h.RecordId = n.HandlerId \
                 WHERE n.Type = 'toast' ORDER BY n.Id DESC LIMIT 20",
            )
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map([], |row| {
                let text = |value: ValueRef| match value {
                    ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                        String::from_utf8_lossy(bytes).into_owned()
                    }
                    _ => String::new(),
                };
                Ok((
                    row.get::<_, i64>(0)?,
                    text(row.get_ref(1)?),
                    text(row.get_ref(2)?),
                ))
            })
            .map_err(|error| error.to_string())?;

        let mut list = Vec::new();
        for (id, app, payload) in rows.flatten() {
            let texts = super::toast_texts(&payload);
            let Some((title, rest)) = texts.split_first() else {
                continue;
            };
            list.push(serde_json::json!({
                "id": id,
                "app": super::app_name(&app),
                "title": title,
                "body": rest.join(" "),
            }));
        }
        serde_json::to_string(&list).map_err(|error| error.to_string())
    }
}

/// The <text> lines of a Windows notification (its xml), without empty ones
#[cfg_attr(not(windows), allow(dead_code))]
fn toast_texts(xml: &str) -> Vec<String> {
    let mut texts = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<text") {
        rest = &rest[start + 5..];
        let Some(open_end) = rest.find('>') else {
            break;
        };
        // "<textBox" and the like aren't lines; "<text/>" is empty
        let tag = &rest[..open_end];
        if !(tag.is_empty() || tag.starts_with(' ')) || tag.ends_with('/') {
            continue;
        }
        rest = &rest[open_end + 1..];
        let Some(end) = rest.find("</text>") else {
            break;
        };
        let text = rest[..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        let text = text.trim();
        if !text.is_empty() {
            texts.push(text.to_string());
        }
        rest = &rest[end..];
    }
    texts
}

/// A readable app name from Windows' app id ("com.squirrel.Discord.Discord" → "Discord")
#[cfg_attr(not(windows), allow(dead_code))]
fn app_name(id: &str) -> String {
    let id = id.split('!').next().unwrap_or(id);
    let id = id.split('_').next().unwrap_or(id);
    let id = id.strip_suffix(".exe").unwrap_or(id);
    id.rsplit(['.', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(id)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{app_name, toast_texts};

    #[test]
    fn notification_texts() {
        let xml = r#"<toast launch="x"><visual><binding template="ToastGeneric"><text hint-maxLines="1">Alex</text><text>gg &amp; &lt;3</text><text/><text>  </text><image src="a.png"/></binding></visual></toast>"#;
        assert_eq!(toast_texts(xml), vec!["Alex", "gg & <3"]);
        assert_eq!(app_name("com.squirrel.Discord.Discord"), "Discord");
        assert_eq!(
            app_name("Microsoft.WindowsStore_8wekyb3d8bbwe!App"),
            "WindowsStore"
        );
        assert_eq!(app_name(r"C:\Program Files\Steam\steam.exe"), "steam");
    }
}
