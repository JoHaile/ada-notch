//! OpenCode usage page: reads the local OpenCode Desktop / `opencode serve`
//! HTTP API (usage limits + today's session stats) on a background worker.
//!
//! Server discovery (all on the worker thread):
//! 1. `ADA_OPENCODE_URL` env or `opencode_url` settings key (skips scanning;
//!    `opencode_user` / `opencode_password` settings keys optional).
//! 2. Basic-auth password read from `service.json` in the OpenCode config dir
//!    (`%USERPROFILE%\.config\opencode`, fallback `%APPDATA%\opencode`),
//!    username `opencode`; empty/missing password means no auth, still probe.
//! 3. Enumerate loopback TCP listeners (Windows IP Helper) and probe each for
//!    `/api/experimental/usage/limits` with a 300 ms timeout; first hit wins.
//!
//! The discovered base URL is cached; any request error clears the cache and
//! re-discovers on the next 60 s cycle.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use windows::Win32::Foundation::FALSE;
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::gfx::{Align, Color, DrawCtx, Point, Rect, TextStyle, Weight};
use crate::pages::Page;
use crate::theme;
use crate::worker::Waker;

pub const CARD_ACCENT: Color = Color::rgba(0.243, 0.859, 0.522, 1.0);

const TITLE: &str = "OpenCode";
const REFRESH_SECS: u64 = 60;
/// Timeout for data requests once the server is known.
const REQUEST_TIMEOUT_MS: u64 = 5_000;
/// Timeout for probing candidate loopback ports during discovery.
const PROBE_TIMEOUT_MS: u64 = 300;
const LIMITS_PATH: &str = "/api/experimental/usage/limits";
const STATS_PATH: &str = "/api/experimental/session/stats";
/// `ulAf` for `GetExtendedTcpTable`: AF_INET (IPv4).
const AF_INET: u32 = 2;
const DAY_MS: i64 = 86_400_000;
/// settings.txt key holding a fixed base URL; skips discovery.
const SETTINGS_URL_KEY: &str = "opencode_url";
/// env var holding a fixed base URL; skips discovery.
const ENV_URL_KEY: &str = "ADA_OPENCODE_URL";
const SETTINGS_USER_KEY: &str = "opencode_user";
const SETTINGS_PASSWORD_KEY: &str = "opencode_password";
/// settings.txt key holding a fixed base URL (alias checked with env first).
const SERVICE_PASSWORD_KEY: &str = "password";
const AUTH_USER: &str = "opencode";

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct Meter {
    /// USED fraction, 0..100.
    pub percent: f32,
    pub limited: bool,
    pub resets_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Allowance {
    pub rolling: Meter,
    pub weekly: Meter,
    pub monthly: Meter,
}

#[derive(Clone, Debug)]
pub struct Budget {
    pub id: String,
    pub limit: f32,
    pub spent: f32,
    #[allow(dead_code)]
    pub resets_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Today {
    pub sessions: u64,
    pub prompts: u64,
    pub steps: u64,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f32,
    pub top_model: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Workspace display name (unused for layout today; kept for consumers).
    #[allow(dead_code)]
    pub workspace: Option<String>,
    /// OpenCode console URL (unused for layout today; kept for consumers).
    #[allow(dead_code)]
    pub usage_url: Option<String>,
    pub go: Option<Allowance>,
    pub budgets: Vec<Budget>,
    pub today: Option<Today>,
    pub updated_ms: i64,
}

pub enum Update {
    Ok(Box<Snapshot>),
    Err(String),
}

#[derive(Clone, Debug)]
pub enum State {
    Loading,
    Ready,
    /// Carries a human-readable reason (not shown verbatim in the placeholder).
    #[allow(dead_code)]
    Unavailable(String),
}

/// Result of `parse_usage_limits`.
#[derive(Clone, Debug, Default)]
pub struct UsageLimits {
    pub workspace: Option<String>,
    pub usage_url: Option<String>,
    pub go: Option<Allowance>,
    pub budgets: Vec<Budget>,
}

// ---------------------------------------------------------------------------
// Parsing (pure)
// ---------------------------------------------------------------------------

fn json_f32(v: &Value) -> Option<f32> {
    v.as_f64().map(|f| f as f32)
}

fn json_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().map(|f| if f < 0.0 { 0 } else { f as u64 }))
}

fn json_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Unwraps `{ "data": ... }` when present and an object, else root.
fn unwrap_data(v: &Value) -> &Value {
    match v.get("data") {
        Some(d) if d.is_object() => d,
        _ => v,
    }
}

fn parse_meter(v: Option<&Value>) -> Meter {
    let Some(v) = v.filter(|v| v.is_object()) else {
        return Meter::default();
    };
    let percent = v
        .get("percent")
        .and_then(json_f32)
        .unwrap_or(0.0)
        .clamp(0.0, 100.0);
    let limited = v.get("limited").and_then(Value::as_bool).unwrap_or(false);
    let resets_at_ms = v
        .get("resetsAt")
        .or_else(|| v.get("resets_at"))
        .and_then(json_i64)
        .filter(|&t| t > 0);
    Meter {
        percent,
        limited,
        resets_at_ms,
    }
}

fn parse_budget(v: &Value) -> Option<Budget> {
    if !v.is_object() {
        return None;
    }
    let id = v
        .get("id")
        .and_then(json_str)
        .or_else(|| v.get("id").and_then(|i| json_i64(i)).map(|i| i.to_string()))?;
    let limit = v.get("limit").and_then(json_f32).unwrap_or(0.0);
    let spent = v.get("spent").and_then(json_f32).unwrap_or(0.0);
    let resets_at_ms = v
        .get("resetsAt")
        .or_else(|| v.get("resets_at"))
        .and_then(json_i64)
        .filter(|&t| t > 0);
    Some(Budget {
        id,
        limit,
        spent,
        resets_at_ms,
    })
}

/// Parses `GET /api/experimental/usage/limits`. Tolerates a `data` wrapper,
/// missing `go`, and missing `budgets`.
pub fn parse_usage_limits(v: &Value) -> UsageLimits {
    let data = unwrap_data(v);

    let workspace = data
        .get("workspace")
        .filter(|w| w.is_object())
        .and_then(|w| {
            json_str(w.get("name").unwrap_or(&Value::Null))
                .or_else(|| json_str(w.get("id").unwrap_or(&Value::Null)))
        });
    let usage_url = data
        .get("workspace")
        .and_then(|w| w.get("usageURL").or_else(|| w.get("usage_url")))
        .and_then(json_str);

    let go = data.get("go").filter(|g| g.is_object()).map(|g| Allowance {
        rolling: parse_meter(g.get("rolling")),
        weekly: parse_meter(g.get("weekly")),
        monthly: parse_meter(g.get("monthly")),
    });

    let budgets = data
        .get("budgets")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_budget).collect())
        .unwrap_or_default();

    UsageLimits {
        workspace,
        usage_url,
        go,
        budgets,
    }
}

/// Parses `GET /api/experimental/session/stats`. Tolerates a `data` wrapper,
/// missing `tokens`, missing `cache`, and missing `models`.
pub fn parse_today(v: &Value) -> Option<Today> {
    let data = unwrap_data(v);
    if !data.is_object() {
        return None;
    }

    let tokens = data.get("tokens").filter(|t| t.is_object());
    let num = |key: &str| {
        tokens
            .and_then(|t| t.get(key))
            .and_then(json_u64)
            .unwrap_or(0)
    };
    let cache = tokens
        .and_then(|t| t.get("cache"))
        .filter(|c| c.is_object());
    let cache_num = |key: &str| {
        cache
            .and_then(|c| c.get(key))
            .and_then(json_u64)
            .unwrap_or(0)
    };

    let cost = data.get("cost").and_then(json_f32).unwrap_or(0.0);

    // Top model: highest cost, tie-broken by steps; first listed on a tie.
    let top_model = data
        .get("models")
        .and_then(Value::as_array)
        .and_then(|models| {
            let mut best: Option<(f32, u64, String)> = None;
            for m in models {
                let Some(id) = m
                    .get("model")
                    .and_then(|model| model.get("id"))
                    .and_then(json_str)
                else {
                    continue;
                };
                let mcost = m.get("cost").and_then(json_f32).unwrap_or(0.0);
                let steps = m.get("steps").and_then(json_u64).unwrap_or(0);
                let better = match &best {
                    None => true,
                    Some((bc, bs, _)) => mcost > *bc || (mcost == *bc && steps > *bs),
                };
                if better {
                    best = Some((mcost, steps, id));
                }
            }
            best.map(|(_, _, id)| id)
        });

    Some(Today {
        sessions: data.get("sessions").and_then(json_u64).unwrap_or(0),
        prompts: data.get("prompts").and_then(json_u64).unwrap_or(0),
        steps: data.get("steps").and_then(json_u64).unwrap_or(0),
        input: num("input"),
        output: num("output"),
        reasoning: num("reasoning"),
        cache_read: cache_num("read"),
        cache_write: cache_num("write"),
        cost,
        top_model,
    })
}

// ---------------------------------------------------------------------------
// Local time helpers (approach proven in pages/claude.rs)
// ---------------------------------------------------------------------------

fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Civil date (proleptic Gregorian) to days since 1970-01-01.
pub fn ymd_to_days(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Local UTC offset in seconds, rounded to the nearest 15 minutes.
fn local_offset_secs(utc_secs: i64) -> i64 {
    let st = unsafe { GetLocalTime() };
    let local_days = ymd_to_days(st.wYear as i32, st.wMonth as u32, st.wDay as u32);
    let local_secs =
        local_days * 86_400 + st.wHour as i64 * 3_600 + st.wMinute as i64 * 60 + st.wSecond as i64;
    let raw = local_secs - utc_secs;
    let q = 900_i64;
    if raw >= 0 {
        ((raw + q / 2) / q) * q
    } else {
        ((raw - q / 2) / q) * q
    }
}

/// Pure part of `start_of_today_local_ms`: midnight of `local_now_ms`.
pub fn local_day_start(local_now_ms: i64) -> i64 {
    local_now_ms - local_now_ms.rem_euclid(DAY_MS)
}

/// Epoch ms of local midnight at the start of today, given current epoch ms.
pub fn start_of_today_local_ms(now_ms: i64) -> i64 {
    let offset_ms = local_offset_secs(now_ms / 1_000) * 1_000;
    local_day_start(now_ms + offset_ms) - offset_ms
}

// ---------------------------------------------------------------------------
// Formatting (pure)
// ---------------------------------------------------------------------------

/// Compact number: `845`, `845K`, `1.2M`.
pub fn format_compact(n: u64) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        format!("{m:.1}M")
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        format!("{k:.0}K")
    } else {
        n.to_string()
    }
}

/// `$0.00`, 2 decimals; `0 < cost < 0.01` gets 4 decimals.
pub fn format_money(cost: f32) -> String {
    if cost > 0.0 && cost < 0.01 {
        format!("${cost:.4}")
    } else {
        format!("${cost:.2}")
    }
}

/// Cache-hit percent: `cache_read / (cache_read + cache_write + input) * 100`.
pub fn cache_hit(cache_read: u64, cache_write: u64, input: u64) -> f32 {
    let denom = cache_read + cache_write + input;
    if denom == 0 {
        0.0
    } else {
        cache_read as f32 / denom as f32 * 100.0
    }
}

/// `resets in X` / `resets now`, like claude's `format_countdown`, but epoch
/// ms; `<1m`, `3h 12m`, `4d 5h`.
pub fn format_resets(at_ms: i64) -> String {
    format_resets_at(at_ms, now_utc_ms())
}

pub fn format_resets_at(at_ms: i64, now_ms: i64) -> String {
    let diff_ms = at_ms.saturating_sub(now_ms);
    if diff_ms <= 0 {
        return "resets now".to_string();
    }
    let total_mins = diff_ms / 60_000;
    if total_mins == 0 {
        return "resets in <1m".to_string();
    }
    let days = total_mins / 1_440;
    let hours = (total_mins % 1_440) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        format!("resets in {days}d {hours}h")
    } else if hours > 0 {
        format!("resets in {hours}h {mins}m")
    } else {
        format!("resets in {mins}m")
    }
}

/// Local `hh:mm`.
pub fn format_updated(ms: i64) -> String {
    let offset_ms = local_offset_secs(ms / 1_000) * 1_000;
    let local_ms = ms + offset_ms;
    let secs = local_ms.rem_euclid(DAY_MS) / 1_000;
    let hour = secs / 3_600;
    let minute = (secs % 3_600) / 60;
    format!("{hour:02}:{minute:02}")
}

fn resets_text(at_ms: Option<i64>) -> String {
    at_ms.map(format_resets).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Server discovery
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Discovered {
    base_url: String,
    authorization: Option<String>,
}

struct Discovery {
    override_url: Option<String>,
    override_user: Option<String>,
    override_password: Option<String>,
    cached: Option<Discovered>,
}

impl Discovery {
    fn new(
        override_url: Option<String>,
        override_user: Option<String>,
        override_password: Option<String>,
    ) -> Self {
        Self {
            override_url,
            override_user,
            override_password,
            cached: None,
        }
    }

    fn clear(&mut self) {
        self.cached = None;
    }

    fn discovered(&mut self) -> Result<Discovered, String> {
        if let Some(c) = &self.cached {
            return Ok(c.clone());
        }
        let found = self.discover()?;
        self.cached = Some(found.clone());
        Ok(found)
    }

    fn discover(&self) -> Result<Discovered, String> {
        if let Some(url) = &self.override_url {
            let authorization = match (&self.override_user, &self.override_password) {
                (None, None) => None,
                (user, pass) => Some(crate::http::basic_auth(
                    user.as_deref().unwrap_or(AUTH_USER),
                    pass.as_deref().unwrap_or(""),
                )),
            };
            return Ok(Discovered {
                base_url: url.clone(),
                authorization,
            });
        }
        let base_url = scan_for_base_url()?;
        let authorization = read_service_password()
            .filter(|p| !p.is_empty())
            .map(|pass| crate::http::basic_auth(AUTH_USER, &pass));
        Ok(Discovered {
            base_url,
            authorization,
        })
    }

    fn refresh(&mut self) -> Update {
        let found = match self.discovered() {
            Ok(f) => f,
            Err(e) => {
                self.clear();
                return Update::Err(e);
            }
        };
        let base = found.base_url.clone();
        let auth = found.authorization.clone();

        // 1) usage limits
        let limits_url = format!("{base}{LIMITS_PATH}");
        let limits =
            match crate::http::get_local_json(&limits_url, auth.as_deref(), REQUEST_TIMEOUT_MS) {
                Ok(v) => parse_usage_limits(&v),
                Err(e) => {
                    self.clear();
                    return Update::Err(e);
                }
            };

        // 2) today's session stats (local-midnight -> now)
        let now_ms = now_utc_ms();
        let from_ms = start_of_today_local_ms(now_ms);
        let stats_url = format!("{base}{STATS_PATH}?from={from_ms}&to={now_ms}&tools=none");
        let today =
            match crate::http::get_local_json(&stats_url, auth.as_deref(), REQUEST_TIMEOUT_MS) {
                Ok(v) => parse_today(&v),
                Err(_) => {
                    self.clear();
                    None
                }
            };

        Update::Ok(Box::new(Snapshot {
            workspace: limits.workspace,
            usage_url: limits.usage_url,
            go: limits.go,
            budgets: limits.budgets,
            today,
            updated_ms: now_utc_ms(),
        }))
    }
}

/// Finds the OpenCode base URL: explicit override first, else scan loopback.
#[allow(dead_code)] // standalone convenience; `Discovery` does its own scan.
pub fn find_base_url() -> Result<String, String> {
    if let Some(url) = override_url_from_env_and_settings() {
        return Ok(url);
    }
    scan_for_base_url()
}

fn override_url_from_env_and_settings() -> Option<String> {
    let env = std::env::var(ENV_URL_KEY)
        .ok()
        .filter(|v| !v.trim().is_empty());
    let settings = crate::store::read_kv("settings.txt");
    let from_settings = settings
        .get(SETTINGS_URL_KEY)
        .cloned()
        .filter(|v| !v.trim().is_empty());
    env.or(from_settings)
        .map(|u| u.trim().trim_end_matches('/').to_string())
}

fn scan_for_base_url() -> Result<String, String> {
    let authorization = read_service_password()
        .filter(|p| !p.is_empty())
        .map(|pass| crate::http::basic_auth(AUTH_USER, &pass));
    let ports = listening_loopback_ports();
    if ports.is_empty() {
        return Err("no OpenCode server found on 127.0.0.1".to_string());
    }
    for port in ports {
        let url = format!("http://127.0.0.1:{port}");
        let probe_url = format!("{url}{LIMITS_PATH}");
        if let Ok(v) =
            crate::http::get_local_json(&probe_url, authorization.as_deref(), PROBE_TIMEOUT_MS)
        {
            if has_usage_shape(&v) {
                return Ok(url);
            }
        }
    }
    Err("no OpenCode server found on 127.0.0.1".to_string())
}

/// JSON has `data` or `workspace` (directly or under `data`).
fn has_usage_shape(v: &Value) -> bool {
    if v.get("workspace").is_some() || v.get("data").is_some() {
        return true;
    }
    v.get("data").and_then(|d| d.get("workspace")).is_some()
}

/// Paths to `service.json`, first existing wins: user profile config dir,
/// then `%APPDATA%\opencode`.
fn service_json_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        out.push(
            PathBuf::from(profile)
                .join(".config")
                .join("opencode")
                .join("service.json"),
        );
    }
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(appdata).join("opencode").join("service.json"));
    }
    out
}

fn read_service_password() -> Option<String> {
    service_json_paths().into_iter().find_map(|path| {
        let raw = std::fs::read_to_string(path).ok()?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        v.get(SERVICE_PASSWORD_KEY)
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

/// Loopback (127.0.0.1 / 0.0.0.0) TCP listening ports via Windows IP Helper.
fn listening_loopback_ports() -> Vec<u16> {
    let mut ports = Vec::new();
    unsafe {
        let mut size: u32 = 0;
        // First call: learn the buffer size.
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            FALSE,
            AF_INET,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if size == 0 {
            return ports;
        }
        // 4-byte aligned scratch buffer, with slack for listeners appearing.
        let words = (size as usize + 3) / 4 + 16;
        let mut buf = vec![0u32; words];
        let ret = GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut size,
            FALSE,
            AF_INET,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        if ret != 0 {
            return ports;
        }
        let table = buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
        let num_entries = (*table).dwNumEntries as usize;
        let rows = std::ptr::addr_of!((*table).table).cast::<MIB_TCPROW_OWNER_PID>();
        for i in 0..num_entries {
            let row = &*rows.add(i);
            let addr = row.dwLocalAddr;
            // Network byte order: 127.0.0.1 == 0x0100007F; accept both orders + 0.0.0.0.
            let loopback_or_any = addr == 0x0100_007F || addr == 0x7F00_0001 || addr == 0;
            if !loopback_or_any {
                continue;
            }
            // Low 16 bits hold the port in network byte order.
            let port = u16::from_be((row.dwLocalPort & 0xFFFF) as u16);
            if port != 0 {
                ports.push(port);
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

// ---------------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------------

pub struct OpenCodePage {
    rx: mpsc::Receiver<Update>,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    pub state: State,
}

impl OpenCodePage {
    pub fn new(waker: Waker) -> Self {
        let settings = crate::store::read_kv("settings.txt");
        let override_url = override_url_from_env_and_settings();
        let override_user = settings
            .get(SETTINGS_USER_KEY)
            .cloned()
            .filter(|v| !v.is_empty());
        let override_password = settings
            .get(SETTINGS_PASSWORD_KEY)
            .cloned()
            .filter(|v| !v.is_empty());

        let (tx, rx) = mpsc::channel();
        crate::worker::spawn("opencode", move || {
            let mut discovery = Discovery::new(override_url, override_user, override_password);
            loop {
                let update = discovery.refresh();
                let _ = tx.send(update);
                waker.wake();
                std::thread::sleep(Duration::from_secs(REFRESH_SECS));
            }
        });

        Self {
            rx,
            snapshot: None,
            error: None,
            state: State::Loading,
        }
    }

    fn draw_placeholder(&self, ctx: &mut DrawCtx, area: Rect, title: &str, hint: Option<&str>) {
        let inner = area.inset(0.0, 2.0);
        ctx.stroke_rect(inner, 10.0, theme::BORDER, 1.0, true);
        let style = TextStyle::new(12.5, Weight::Medium, theme::TEXT_DIM);
        match hint {
            None => ctx.text(title, inner, style.align(Align::Center)),
            Some(hint) => {
                let (top, bottom) = inner.split_top(inner.h * 0.5);
                ctx.text(title, top, style.align(Align::Center));
                ctx.text(
                    hint,
                    bottom,
                    TextStyle::new(10.5, Weight::Regular, theme::TEXT_FAINT).align(Align::Center),
                );
            }
        }
    }
}

impl Page for OpenCodePage {
    fn title(&self) -> String {
        TITLE.to_string()
    }

    fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.rx.try_recv() {
            match update {
                Update::Ok(snap) => {
                    self.snapshot = Some(*snap);
                    self.error = None;
                    self.state = State::Ready;
                }
                Update::Err(e) => {
                    self.error = Some(e.clone());
                    self.state = State::Unavailable(e);
                }
            }
            changed = true;
        }
        changed
    }

    fn tick(&mut self) -> bool {
        false
    }

    fn draw(&mut self, ctx: &mut DrawCtx, area: Rect) {
        let has_snapshot = self.snapshot.is_some();
        if !has_snapshot {
            match &self.state {
                State::Loading => self.draw_placeholder(ctx, area, "Loading usage…", None),
                State::Unavailable(_) => self.draw_placeholder(
                    ctx,
                    area,
                    "OpenCode isn't running",
                    Some("start OpenCode Desktop or `opencode serve`"),
                ),
                State::Ready => self.draw_placeholder(ctx, area, "Loading usage…", None),
            }
            return;
        }
        let snap = self.snapshot.clone().expect("checked above");
        draw_ready(ctx, area, &snap);
    }

    fn card_accent(&self) -> Option<Color> {
        Some(CARD_ACCENT)
    }

    fn draw_card(&mut self, ctx: &mut DrawCtx, area: Rect) {
        ctx.push_clip(area);
        let (header, rest) = area.split_top(18.0);
        draw_opencode_mark(ctx, header.x + 8.0, header.y + 3.0, 14.0, 12.0);
        let title_x = header.x + 24.0;
        ctx.text(
            TITLE,
            Rect::new(
                title_x,
                header.y,
                (header.right() - title_x).max(0.0),
                header.h,
            ),
            TextStyle::new(12.5, Weight::Bold, theme::TEXT),
        );

        if let Some(snap) = &self.snapshot {
            let prompts = snap.today.as_ref().map(|t| t.prompts).unwrap_or(0);
            let steps = snap.today.as_ref().map(|t| t.steps).unwrap_or(0);
            let tokens = snap
                .today
                .as_ref()
                .map(|t| t.input + t.output + t.reasoning)
                .unwrap_or(0);
            let top_gap = 4.0;
            let row_gap = 5.0;
            let rows_y = rest.y + top_gap;
            // hero + secondary + third line
            let row_h = ((rest.bottom() - rows_y - 2.0 * row_gap) / 3.0).max(8.0);

            // hero: big prompts + "prompts today"
            let hero = Rect::new(rest.x, rows_y, rest.w, row_h);
            let (num_rect, cap_rect) = hero.split_left(hero.w * 0.5);
            ctx.text(
                &prompts.to_string(),
                num_rect,
                TextStyle::new((row_h * 0.85).clamp(13.0, 20.0), Weight::Bold, theme::TEXT),
            );
            ctx.text(
                "prompts today",
                cap_rect,
                TextStyle::new(10.5, Weight::Medium, theme::TEXT_DIM).align(Align::Right),
            );

            let secondary = Rect::new(rest.x, rows_y + row_h + row_gap, rest.w, row_h);
            ctx.text(
                &format!("{steps} steps · {} tok", format_compact(tokens)),
                secondary,
                TextStyle::new(10.5, Weight::Medium, theme::TEXT_DIM),
            );

            let third = Rect::new(rest.x, rows_y + 2.0 * (row_h + row_gap), rest.w, row_h);
            let third_text = if let Some(go) = &snap.go {
                format!("{}% used · Rolling 5h", go.rolling.percent.round() as i64)
            } else {
                snap.today
                    .as_ref()
                    .and_then(|t| t.top_model.clone())
                    .unwrap_or_default()
            };
            ctx.text(
                &third_text,
                third,
                TextStyle::new(10.5, Weight::Regular, theme::TEXT_DIM),
            );
        } else {
            ctx.text(
                "No usage data",
                rest,
                TextStyle::new(11.0, Weight::Medium, theme::TEXT_DIM).align(Align::Center),
            );
        }
        ctx.pop_clip();
    }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

fn draw_opencode_mark(ctx: &mut DrawCtx, x: f32, y: f32, w: f32, h: f32) {
    let style = TextStyle::new(11.0, Weight::Bold, theme::TEXT);
    // ">_" mark: chevron + underscore.
    ctx.text(">", Rect::new(x, y, w * 0.5, h), style);
    ctx.text("_", Rect::new(x + w * 0.5, y, w * 0.5, h), style);
}

fn draw_ready(ctx: &mut DrawCtx, area: Rect, snap: &Snapshot) {
    let gap = 12.0;
    let footer_h = 14.0;
    let inner = area.inset(2.0, 2.0);
    let (main, footer) = inner.split_top((inner.h - footer_h).max(0.0));

    let ring_mode = snap.go.is_some() || !snap.budgets.is_empty();
    if ring_mode {
        draw_ring_layout(ctx, main, snap, gap);
    } else {
        draw_simple_layout(ctx, main, snap, gap);
    }

    // Footer: `updated hh:mm` local + top model id.
    let mut footer_text = format!("updated {}", format_updated(snap.updated_ms));
    if let Some(model) = snap.today.as_ref().and_then(|t| t.top_model.as_deref()) {
        footer_text.push_str(" · ");
        footer_text.push_str(model);
    }
    ctx.text(
        &footer_text,
        footer,
        TextStyle::new(9.5, Weight::Regular, theme::TEXT_FAINT),
    );
}

fn draw_simple_layout(ctx: &mut DrawCtx, area: Rect, snap: &Snapshot, gap: f32) {
    let card_w = ((area.w - gap) / 2.0).max(0.0);
    let card_h = area.h.max(0.0);
    let left = Rect::new(area.x, area.y, card_w, card_h);
    let right = Rect::new(area.x + card_w + gap, area.y, card_w, card_h);

    // LEFT: Today
    let (sessions, prompts, steps, cost) = match &snap.today {
        Some(t) => (t.sessions, t.prompts, t.steps, t.cost),
        None => (0, 0, 0, 0.0),
    };
    let today_rows = vec![
        ("prompts".to_string(), prompts.to_string()),
        ("steps".to_string(), steps.to_string()),
        ("sessions".to_string(), sessions.to_string()),
        ("cost".to_string(), format_money(cost)),
    ];
    draw_kv_card(ctx, left, "Today", &today_rows);

    // RIGHT: Tokens
    let (input, output, reasoning, cache_read, cache_write) = match &snap.today {
        Some(t) => (t.input, t.output, t.reasoning, t.cache_read, t.cache_write),
        None => (0, 0, 0, 0, 0),
    };
    let hit = cache_hit(cache_read, cache_write, input);
    let token_rows = vec![
        ("input".to_string(), format_compact(input)),
        ("output".to_string(), format_compact(output)),
        ("reasoning".to_string(), format_compact(reasoning)),
        ("cache read".to_string(), format_compact(cache_read)),
        ("cache hit".to_string(), format!("{hit:.0}%")),
    ];
    draw_kv_card(ctx, right, "Tokens", &token_rows);
}

fn draw_ring_layout(ctx: &mut DrawCtx, area: Rect, snap: &Snapshot, gap: f32) {
    let strip_h = 22.0;
    let body_h = (area.h - strip_h - 4.0).max(0.0);
    let card_w = ((area.w - gap) / 2.0).max(0.0);
    let top_y = area.y;

    let left = Rect::new(area.x, top_y, card_w, body_h);
    let right = Rect::new(area.x + card_w + gap, top_y, card_w, body_h);

    // budgets (max 2) + optional monthly bar carve space off the right card bottom
    let budgets_shown = snap.budgets.len().min(2);
    let monthly = snap.go.as_ref().map(|g| &g.monthly);
    let extras = budgets_shown + monthly.is_some() as usize;
    let extras_h = (extras as f32 * 13.0).min(body_h * 0.5);
    let (right_ring, right_extras) = right.split_top((body_h - extras_h).max(0.0));

    match &snap.go {
        Some(go) => {
            draw_ring_card(
                ctx,
                left,
                "Rolling 5 hours",
                &go.rolling,
                &resets_text(go.rolling.resets_at_ms),
            );
            draw_ring_card(
                ctx,
                right_ring,
                "This week",
                &go.weekly,
                &resets_text(go.weekly.resets_at_ms),
            );
        }
        None => {
            // budgets-only mode: left/right slots for the first two budgets
            ctx.fill_rect(left, 10.0, theme::CARD);
            ctx.fill_rect(right_ring, 10.0, theme::CARD);
            if let Some(b) = snap.budgets.first() {
                draw_budget_in(ctx, left, b);
            }
            if let Some(b) = snap.budgets.get(1) {
                draw_budget_in(ctx, right_ring, b);
            }
        }
    }

    // extras under right: monthly bar + budgets (max 2)
    let mut extra_y = right_extras.y + 2.0;
    if let Some(m) = monthly {
        let r = Rect::new(
            right_extras.x + 4.0,
            extra_y,
            (right_extras.w - 8.0).max(0.0),
            11.0,
        );
        draw_small_bar(
            ctx,
            r,
            "This month",
            m.percent / 100.0,
            &format!("{:.0}%", m.percent),
        );
        extra_y += 13.0;
    }
    let list_budgets = if snap.go.is_some() {
        &snap.budgets[..]
    } else {
        &[]
    };
    for b in list_budgets.iter().take(2) {
        let r = Rect::new(
            right_extras.x + 4.0,
            extra_y,
            (right_extras.w - 8.0).max(0.0),
            11.0,
        );
        let frac = if b.limit > 0.0 {
            (b.spent / b.limit).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let value = format!("{} / {}", format_money(b.spent), format_money(b.limit));
        draw_small_bar(ctx, r, &b.id, frac, &value);
        extra_y += 13.0;
    }

    // third compact card row below: Today
    let strip = Rect::new(area.x, area.y + body_h + 4.0, area.w, strip_h);
    draw_today_strip(ctx, strip, snap.today.as_ref());
}

fn draw_ring_card(ctx: &mut DrawCtx, card: Rect, label: &str, meter: &Meter, reset_text: &str) {
    ctx.fill_rect(card, 10.0, theme::CARD);

    let radius = (card.h / 2.0 - 10.0).clamp(12.0, 26.0);
    let stroke = 5.0;
    let ring_center = Point {
        x: card.x + 11.0 + radius,
        y: card.center().y,
    };
    let ring_rect = Rect::new(
        ring_center.x - radius,
        ring_center.y - radius,
        radius * 2.0,
        radius * 2.0,
    );

    let col_x = ring_center.x + radius + 10.0;
    let col_w = (card.right() - 10.0 - col_x).max(0.0);

    let color = used_color(meter.percent);
    let frac = (meter.percent / 100.0).clamp(0.0, 1.0);
    ctx.stroke_circle(ring_center, radius, color.with_alpha(0.18), stroke);
    if frac > 0.0 {
        ctx.arc(ring_center, radius, frac, color, stroke);
    }
    ctx.text(
        &format!("{:.0}%", meter.percent),
        ring_rect,
        TextStyle::new(12.0, Weight::Bold, theme::TEXT).align(Align::Center),
    );

    ctx.text(
        label,
        Rect::new(col_x, card.y + 8.0, col_w, 15.0),
        TextStyle::new(11.0, Weight::Medium, theme::TEXT_DIM),
    );
    ctx.text(
        &format!("{:.0}% used", meter.percent),
        Rect::new(col_x, card.y + 24.0, col_w, 14.0),
        TextStyle::new(10.5, Weight::Medium, theme::TEXT),
    );
    if !reset_text.is_empty() {
        ctx.text(
            reset_text,
            Rect::new(col_x, card.y + 40.0, col_w, 14.0),
            TextStyle::new(10.0, Weight::Regular, theme::TEXT_DIM),
        );
    }
    if meter.limited {
        ctx.text(
            "limited",
            Rect::new(col_x, card.y + 54.0, col_w, 12.0),
            TextStyle::new(9.5, Weight::Medium, theme::WARN),
        );
    }
}

fn draw_budget_in(ctx: &mut DrawCtx, card: Rect, b: &Budget) {
    let frac = if b.limit > 0.0 {
        (b.spent / b.limit).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar = Rect::new(
        card.x + 8.0,
        card.bottom() - 10.0,
        (card.w - 16.0).max(0.0),
        4.0,
    );
    ctx.text(
        &b.id,
        Rect::new(card.x + 8.0, card.y + 8.0, (card.w - 16.0).max(0.0), 14.0),
        TextStyle::new(11.0, Weight::Medium, theme::TEXT_DIM),
    );
    ctx.text(
        &format!("{} / {}", format_money(b.spent), format_money(b.limit)),
        Rect::new(card.x + 8.0, card.y + 24.0, (card.w - 16.0).max(0.0), 14.0),
        TextStyle::new(10.5, Weight::Medium, theme::TEXT),
    );
    fill_bar(ctx, bar, frac, CARD_ACCENT);
}

fn draw_small_bar(ctx: &mut DrawCtx, r: Rect, label: &str, frac: f32, value: &str) {
    let bar_w = (r.w * 0.45).max(0.0);
    let bar = Rect::new(r.x + r.w - bar_w, r.bottom() - 3.0, bar_w, 3.0);
    let text_w = (r.w - bar_w - 4.0).max(0.0);
    let label_text = format!("{label} {value}");
    ctx.text(
        &label_text,
        Rect::new(r.x, r.y, text_w, r.h),
        TextStyle::new(9.0, Weight::Medium, theme::TEXT_DIM),
    );
    fill_bar(ctx, bar, frac.clamp(0.0, 1.0), CARD_ACCENT);
}

fn fill_bar(ctx: &mut DrawCtx, bar: Rect, frac: f32, color: Color) {
    let radius = bar.h / 2.0;
    ctx.fill_rect(bar, radius, Color::rgba(1.0, 1.0, 1.0, 0.18));
    let frac = frac.clamp(0.0, 1.0);
    if frac > 0.0 {
        let fill_w = (bar.w * frac).min(bar.w);
        ctx.fill_rect(
            Rect::new(bar.x, bar.y, fill_w, bar.h),
            radius.min(fill_w * 0.5),
            color,
        );
    }
}

fn draw_today_strip(ctx: &mut DrawCtx, r: Rect, today: Option<&Today>) {
    ctx.fill_rect(r, 8.0, theme::CARD);
    let (prompts, steps, tokens, cost) = match today {
        Some(t) => (t.prompts, t.steps, t.input + t.output + t.reasoning, t.cost),
        None => (0, 0, 0, 0.0),
    };
    let text = format!(
        "Today · {prompts} prompts · {steps} steps · {} tok · {}",
        format_compact(tokens),
        format_money(cost)
    );
    ctx.text(
        &text,
        r.inset(8.0, 2.0),
        TextStyle::new(10.0, Weight::Medium, theme::TEXT_DIM),
    );
}

fn draw_kv_card(ctx: &mut DrawCtx, card: Rect, title: &str, rows: &[(String, String)]) {
    ctx.fill_rect(card, 10.0, theme::CARD);
    let inner = card.inset(10.0, 8.0);
    let (header, body) = inner.split_top(18.0);
    ctx.text(
        title,
        header,
        TextStyle::new(12.0, Weight::Bold, theme::TEXT),
    );

    let n = rows.len().max(1);
    let row_h = body.h / n as f32;
    for (i, (label, value)) in rows.iter().enumerate() {
        let row = Rect::new(body.x, body.y + i as f32 * row_h, body.w, row_h);
        ctx.text(
            label,
            row,
            TextStyle::new(10.5, Weight::Medium, theme::TEXT_DIM),
        );
        ctx.text(
            value,
            row,
            TextStyle::new(11.5, Weight::Bold, theme::TEXT).align(Align::Right),
        );
    }
}

fn used_color(percent: f32) -> Color {
    if percent >= 90.0 {
        theme::DANGER
    } else if percent >= 75.0 {
        theme::WARN
    } else {
        CARD_ACCENT
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn realistic_limits() -> Value {
        json!({
            "data": {
                "workspace": { "id": "ws_1", "name": "Ada", "usageURL": "https://opencode.ai/workspace/ws_1/usage" },
                "go": {
                    "rolling": { "percent": 42.5, "limited": false, "resetsAt": 1_800_000_000_000_i64 },
                    "weekly": { "percent": 12.0, "limited": true, "resetsAt": 1_800_100_000_000_i64 },
                    "monthly": { "percent": 5.0, "limited": false, "resetsAt": 1_800_200_000_000_i64 }
                },
                "budgets": [
                    { "id": "b1", "limit": 50.0, "spent": 12.5, "resetsAt": 1_800_300_000_000_i64 },
                    { "id": "b2", "limit": 100.0, "spent": 3.0 }
                ]
            }
        })
    }

    #[test]
    fn parse_usage_limits_with_data_wrapper_and_go_and_budgets() {
        let parsed = parse_usage_limits(&realistic_limits());
        assert_eq!(parsed.workspace.as_deref(), Some("Ada"));
        assert_eq!(
            parsed.usage_url.as_deref(),
            Some("https://opencode.ai/workspace/ws_1/usage")
        );
        let go = parsed.go.expect("go present");
        assert!((go.rolling.percent - 42.5).abs() < f32::EPSILON);
        assert_eq!(go.rolling.resets_at_ms, Some(1_800_000_000_000));
        assert!(go.weekly.limited);
        assert!((go.monthly.percent - 5.0).abs() < f32::EPSILON);
        assert_eq!(parsed.budgets.len(), 2);
        assert_eq!(parsed.budgets[0].id, "b1");
        assert!((parsed.budgets[0].limit - 50.0).abs() < f32::EPSILON);
        assert!((parsed.budgets[0].spent - 12.5).abs() < f32::EPSILON);
        assert_eq!(parsed.budgets[0].resets_at_ms, Some(1_800_300_000_000));
        assert_eq!(parsed.budgets[1].resets_at_ms, None);
    }

    #[test]
    fn parse_usage_limits_without_data_wrapper_and_without_go() {
        let root = json!({
            "workspace": { "id": "ws_2" },
            "budgets": [ { "id": "x", "limit": 10, "spent": 1, "resetsAt": 1_800_000_000_000_i64 } ]
        });
        let parsed = parse_usage_limits(&root);
        // falls back to id when name missing
        assert_eq!(parsed.workspace.as_deref(), Some("ws_2"));
        assert!(parsed.go.is_none());
        assert_eq!(parsed.budgets.len(), 1);
        assert_eq!(parsed.budgets[0].id, "x");

        // missing go + missing budgets + missing workspace
        let bare = parse_usage_limits(&json!({}));
        assert!(bare.go.is_none());
        assert!(bare.budgets.is_empty());
        assert!(bare.workspace.is_none());
    }

    #[test]
    fn parse_usage_limits_without_data_still_reads_root() {
        // `data` absent -> root used; `data` non-object -> root used
        let parsed = parse_usage_limits(&json!({ "data": null, "workspace": { "name": "n" } }));
        assert_eq!(parsed.workspace.as_deref(), Some("n"));
    }

    #[test]
    fn parse_today_real_payload_shape() {
        let v = json!({
            "data": {
                "sessions": 3,
                "prompts": 11,
                "steps": 42,
                "tokens": { "input": 1000, "output": 500, "reasoning": 250, "cache": { "read": 800, "write": 100 } },
                "cost": 0.034,
                "models": [
                    { "model": { "id": "gpt-x", "providerID": "openai" }, "steps": 10, "tokens": {}, "cost": 0.01 },
                    { "model": { "id": "claude-y", "providerID": "anthropic" }, "steps": 32, "tokens": {}, "cost": 0.02 }
                ]
            }
        });
        let t = parse_today(&v).expect("today");
        assert_eq!(t.sessions, 3);
        assert_eq!(t.prompts, 11);
        assert_eq!(t.steps, 42);
        assert_eq!(t.input, 1000);
        assert_eq!(t.output, 500);
        assert_eq!(t.reasoning, 250);
        assert_eq!(t.cache_read, 800);
        assert_eq!(t.cache_write, 100);
        assert!((t.cost - 0.034).abs() < 1e-6);
        assert_eq!(t.top_model.as_deref(), Some("claude-y"));
    }

    #[test]
    fn parse_today_unwrapped_and_tolerates_missing_models() {
        let v = json!({
            "sessions": 1, "prompts": 2, "steps": 3,
            "tokens": { "input": 4, "output": 5, "reasoning": 6, "cache": { "read": 7, "write": 8 } },
            "cost": 0.5
        });
        let t = parse_today(&v).expect("today");
        assert!(t.top_model.is_none());
        assert_eq!(t.cache_read, 7);

        // missing tokens entirely
        let sparse = parse_today(&json!({ "sessions": 1 })).expect("today");
        assert_eq!(sparse.input, 0);
        assert_eq!(sparse.cost, 0.0);

        assert!(parse_today(&json!(null)).is_none());
    }

    #[test]
    fn format_compact_works() {
        assert_eq!(format_compact(0), "0");
        assert_eq!(format_compact(845), "845");
        assert_eq!(format_compact(845_000), "845K");
        assert_eq!(format_compact(999), "999");
        assert_eq!(format_compact(1_000), "1K");
        assert_eq!(format_compact(1_200_000), "1.2M");
        assert_eq!(format_compact(1_000_000), "1.0M");
    }

    #[test]
    fn format_money_works() {
        assert_eq!(format_money(0.0), "$0.00");
        assert_eq!(format_money(1.234), "$1.23");
        assert_eq!(format_money(0.01), "$0.01");
        assert_eq!(format_money(0.005), "$0.0050");
        assert_eq!(format_money(0.0099), "$0.0099");
        assert_eq!(format_money(12.5), "$12.50");
    }

    #[test]
    fn cache_hit_works() {
        // cache_read / (cache_read + cache_write + input) * 100
        assert!((cache_hit(800, 100, 100) - 80.0).abs() < 1e-4);
        assert!((cache_hit(50, 25, 25) - 50.0).abs() < 1e-4);
        assert_eq!(cache_hit(0, 0, 0), 0.0);
        assert!((cache_hit(100, 0, 0) - 100.0).abs() < 1e-4);
    }

    #[test]
    fn local_day_start_works() {
        assert_eq!(local_day_start(0), 0);
        assert_eq!(local_day_start(DAY_MS - 1), 0);
        assert_eq!(local_day_start(DAY_MS), DAY_MS);
        assert_eq!(local_day_start(DAY_MS + 3_600_000), DAY_MS);
        assert_eq!(local_day_start(DAY_MS + 3_600_000 + 59_000), DAY_MS);
    }

    #[test]
    fn start_of_today_local_ms_pure_part() {
        // `start_of_today_local_ms` = local_day_start(now + offset) - offset;
        // test the pure `local_day_start` (no Windows API).
        let local_now = DAY_MS + 10 * 3_600_000 + 30 * 60_000; // 10:30 local
        assert_eq!(local_day_start(local_now), DAY_MS);
    }

    #[test]
    fn format_resets_works() {
        let now = 1_800_000_000_000_i64;
        assert_eq!(format_resets_at(now - 1, now), "resets now");
        assert_eq!(format_resets_at(now, now), "resets now");
        assert_eq!(format_resets_at(now + 30_000, now), "resets in <1m");
        assert_eq!(format_resets_at(now + 60_000, now), "resets in 1m");
        assert_eq!(format_resets_at(now + 4 * 60_000, now), "resets in 4m");
        // 3h 12m
        assert_eq!(
            format_resets_at(now + 3 * 3_600_000 + 12 * 60_000, now),
            "resets in 3h 12m"
        );
        // 4d 5h
        assert_eq!(
            format_resets_at(now + 4 * 86_400_000 + 5 * 3_600_000, now),
            "resets in 4d 5h"
        );
        // public wrapper exists and is callable
        let _ = format_resets(now + 60_000);
    }

    #[test]
    fn format_updated_local_hhmm() {
        // pure structure check on the local-clock math via local_day_start round trip
        let ms = 1_800_000_000_000_i64;
        let s = format_updated(ms);
        assert_eq!(s.len(), 5);
        assert_eq!(s.chars().nth(2), Some(':'));
    }
}
