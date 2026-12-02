//! The notch window: geometry and animation, header, page navigation, input
//! routing, file drops and the tray icon.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{RegisterDragDrop, RevokeDragDrop};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::desktop_clock::DesktopClock;
use crate::droptarget::{self, DropData, DropHandler};
use crate::mascot::Mascot;
use crate::notch_theme as theme;
use crate::update;
use ada_core::anim::{ease_out, ease_out_back, smoothstep, Spring};
use ada_core::gfx::{Align, Color, DrawCtx, Gfx, Point, Rect, TextStyle, Weight};
use ada_core::pages::{self, Host, Mouse, Page};
use ada_core::store;
use ada_core::worker::{self, Peek, PeekAction, ShellCmd, Waker, WM_APP_CMD, WM_APP_WAKE};

const WM_APP_TRAY: u32 = WM_APP + 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Sent to top-level windows when the AC adapter is connected or disconnected.
const WM_POWERBROADCAST_MSG: u32 = 0x0218;
const TIMER_ANIM: usize = 1;
const TIMER_TICK: usize = 2;
const TIMER_COLLAPSE: usize = 3;
const TIMER_MASCOT: usize = 4;
const TIMER_PEEK: usize = 5;
/// How long the charger plug-in celebration stays on screen (ms).
const CHARGE_MS: u32 = 2700;
/// Two-finger trackpad swipe: horizontal wheel notches that make one page step.
const SWIPE_STEP: f32 = 0.6;
/// Sign of `WM_MOUSEHWHEEL` that means "next page"; flip if swipes go the wrong way.
const SWIPE_NEXT_SIGN: f32 = 1.0;
/// A fast swipe sends a burst of notches: only one page step per gesture.
const SWIPE_COOLDOWN: Duration = Duration::from_millis(320);
/// A pause longer than this starts a new gesture.
const SWIPE_RESET: Duration = Duration::from_millis(500);
/// Downward wheel notches (one = 1.0) that open the Controls panel.
const WHEEL_OPEN_STEP: f32 = 0.9;
/// A single downward wheel flick larger than this dismisses (collapses) the notch
/// instead of opening Controls — a deliberate swipe-to-close gesture.
const COLLAPSE_FLICK: f32 = 2.0;
const MENU_STARTUP: usize = 1;
const MENU_EXIT: usize = 2;
const MENU_MASCOT: usize = 3;
const MENU_MINIMAL: usize = 4;
const MENU_MONITOR_FIRST: usize = 5;
/// Tray "Background" submenu ids: MENU_BG_FIRST + index into `BACKGROUNDS`.
const MENU_BG_FIRST: usize = 40;
/// Tray "Notch size" submenu ids: MENU_SIZE_FIRST + index into `SIZE_OPTIONS`.
const MENU_SIZE_FIRST: usize = 60;
const MENU_UPDATE: usize = 4_000;
const MENU_SETTINGS: usize = 4_001;
/// Expanded notch background styles: (stored value, label, panel opacity).
/// The collapsed notch always stays solid black so it reads as a notch.
const BACKGROUNDS: &[(&str, &str, f32)] = &[("solid", "Solid", 1.0), ("translucent", "Translucent", 0.72), ("glass", "Glass", 0.5)];
const BG_OPTIONS: &[(&str, &str)] = &[("solid", "Solid"), ("translucent", "Translucent"), ("glass", "Glass")];
const BG_KEY: &str = "background";
const BG_DEFAULT: &str = "translucent";
/// Notch size profiles: stored value, label shown, and the scale applied to
/// every panel dimension. `small` is the original Ada size.
const SIZE_OPTIONS: &[(&str, &str)] = &[("small", "Small"), ("medium", "Medium"), ("large", "Large")];
const SIZE_SCALES: &[f32] = &[1.0, 1.15, 1.3];
const SIZE_KEY: &str = "notch_size";
const SIZE_DEFAULT: &str = "small";
const ADA_CHOICES: &[pages::Choice] = &[
    pages::Choice { label: "Background", key: BG_KEY, options: BG_OPTIONS, default: BG_DEFAULT },
    pages::Choice { label: "Notch size", key: SIZE_KEY, options: SIZE_OPTIONS, default: SIZE_DEFAULT },
];
const SETTINGS_FILE: &str = "settings.txt";
/// Ctrl+Tab / Ctrl+Shift+Tab page switching, registered only while the cursor is on the notch.
const HOTKEY_NEXT: i32 = 1;
const HOTKEY_PREV: i32 = 2;
/// Id of the Overview page (cards of other pages), always first when shown.
const OVERVIEW_ID: &str = "overview";
/// Overview cards in display order with their preferred widths (DIPs); pages
/// Preferred Overview card widths (DIPs) by page id; cards are scaled to fit.
const CARD_WIDTHS: &[(&str, f32)] = &[
    ("media", 220.0),
    ("system", 150.0),
    ("calendar", 206.0),
    ("claude", 156.0),
    ("opencode", 156.0),
    ("football", 196.0),
    ("weather", 160.0),
    ("focus", 170.0),
    ("todo", 186.0),
    ("reminders", 186.0),
];
const OTHER_CARD_W: f32 = 180.0;
/// Cards shown until the user picks their own (setting `overview_cards`).
const DEFAULT_CARDS: &[&str] = &["media", "system", "calendar", "opencode"];
/// Features that start disabled on a fresh config (used when `disabled` key is absent).
const DEFAULT_DISABLED: &[&str] = &["claude"];
const CARDS_KEY: &str = "overview_cards";
/// More than this would make the cards too narrow to read.
const MAX_CARDS: usize = 4;
/// Card editor chips.
const CHIP_W: f32 = 102.0;
const CHIP_H: f32 = 26.0;
const CHIP_GAP: f32 = 6.0;
/// Width of the "move left" zone at a selected chip's right end.
const CHIP_MOVE_W: f32 = 22.0;
/// Look-picker layout, relative to its vertically centered group.
const PICKER_GROUP_H: f32 = 156.0;
const PICKER_LABEL_H: f32 = 12.0;
const PICKER_BG_LABEL_Y: f32 = 36.0;
const PICKER_TILE_W: f32 = 140.0;
const PICKER_TILE_H: f32 = 46.0;
const PICKER_TILE_Y: f32 = 52.0;
const PICKER_SIZE_LABEL_Y: f32 = 106.0;
const PICKER_PILL_W: f32 = 110.0;
const PICKER_PILL_H: f32 = 34.0;
const PICKER_PILL_Y: f32 = 122.0;
const PICKER_GAP: f32 = 12.0;
/// Card content inset from the card edge.
const CARD_PAD_X: f32 = 10.0;
const CARD_PAD_Y: f32 = 6.0;
/// Ada-specific switches listed after the features on the Settings page.
const ADA_FLAGS: &[pages::Flag] = &[
    pages::Flag { label: "Mascot", key: "mascot", default_on: true },
    pages::Flag { label: "Minimal notch", key: "minimal", default_on: false },
    pages::Flag { label: "Desktop clock", key: "desktopclock", default_on: false },
    pages::Flag { label: "Hide from screen sharing", key: "nocapture", default_on: true },
    pages::Flag { label: "Check for updates", key: "updates", default_on: true },
];
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("Ada");

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Battery {
    percent: Option<u8>,
    plugged: bool,
}

fn read_battery() -> Battery {
    // Development aid: `ADA_TEST_BATTERY=64` pretends the machine is charging
    // at 64% (to preview the battery UI on a desktop).
    if let Ok(value) = std::env::var("ADA_TEST_BATTERY") {
        if let Ok(percent) = value.trim().parse::<u8>() {
            return Battery { percent: Some(percent.min(100)), plugged: true };
        }
    }
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe {
        let _ = GetSystemPowerStatus(&mut s);
    }
    let has_battery = s.BatteryFlag != 128 && s.BatteryFlag != 255;
    Battery {
        percent: (has_battery && s.BatteryLifePercent <= 100).then_some(s.BatteryLifePercent),
        plugged: s.ACLineStatus == 1,
    }
}

fn battery_fraction(battery: &Battery) -> f32 {
    battery.percent.map_or(0.0, |p| p as f32 / 100.0)
}

/// Fill color of the Apple-style battery glyph.
fn battery_color(battery: &Battery) -> Color {
    if battery.plugged {
        theme::CHARGE_GREEN
    } else {
        match battery.percent {
            Some(p) if p <= 15 => theme::DANGER,
            Some(p) if p <= 30 => theme::WARN,
            _ => theme::TEXT,
        }
    }
}

/// The charger plug-in celebration: the notch grows partway and the battery
/// fills up inside a burst of rings and sparks.
#[derive(Clone, Copy)]
struct ChargeBurst {
    started: Instant,
    /// Fill levels (0..1) the hero battery sweeps between.
    from: f32,
    to: f32,
    percent: u8,
}

struct Monitor {
    handle: HMONITOR,
    rect: RECT,
    device: String,
    primary: bool,
}

fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn collect(handle: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(handle, (&mut info as *mut MONITORINFOEXW).cast()).as_bool() {
            let end = info.szDevice.iter().position(|&ch| ch == 0).unwrap_or(info.szDevice.len());
            let monitors = &mut *(data.0 as *mut Vec<Monitor>);
            monitors.push(Monitor {
                handle,
                rect: info.monitorInfo.rcMonitor,
                device: String::from_utf16_lossy(&info.szDevice[..end]),
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        true.into()
    }

    let mut result: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut result as *mut _ as isize));
    }
    result.sort_by(|a, b| b.primary.cmp(&a.primary).then_with(|| a.device.cmp(&b.device)));
    result
}

fn selected_monitor<'a>(monitors: &'a [Monitor], device: Option<&str>) -> Option<&'a Monitor> {
    monitors.iter()
        .find(|m| Some(m.device.as_str()) == device)
        .or_else(|| monitors.iter().find(|m| m.primary))
}

/// A separate composition target lets the old graphics survive a failed DPI change.
fn create_gfx(parent: HWND, px_w: i32, px_h: i32, scale: f32) -> Result<(HWND, Gfx)> {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            w!("Static"),
            None,
            WS_CHILD | WS_DISABLED,
            0,
            0,
            px_w,
            px_h,
            parent,
            None,
            None,
            None,
        )?;
        match Gfx::new(hwnd, px_w as u32, px_h as u32, scale) {
            Ok(gfx) => Ok((hwnd, gfx)),
            Err(err) => {
                let _ = DestroyWindow(hwnd);
                Err(err)
            }
        }
    }
}

struct App {
    hwnd: HWND,
    gfx_hwnd: HWND,
    gfx: Gfx,
    scale: f32,
    monitor: Option<String>,
    /// 0 = collapsed, 1 = expanded panel (drives the expanded content fade).
    expand: Spring,
    /// Notch size in DIPs; targets come from `update_targets`.
    width: Spring,
    height: Spring,
    /// 0..1 fade of the peek content.
    peek_t: Spring,
    page_shift: Spring,
    last_frame: Instant,
    animating: bool,
    /// Current TIMER_ANIM period: 1 ms while springs move, ~30 fps for ambient
    /// animation only (audio bars, mascot).
    anim_interval: u32,
    /// Last window region applied, to skip redundant SetWindowRgn calls.
    last_region: (i32, i32, i32),
    /// True while hidden because a fullscreen app (game, video, slideshow) is in front.
    hidden_for_fullscreen: bool,
    hovering: bool,
    keyboard: bool,
    pages: Vec<Box<dyn Page>>,
    /// Feature id of each entry in `pages` (same order).
    page_ids: Vec<&'static str>,
    current: usize,
    battery: Battery,
    /// Smoothly follows the battery level so the glyph's fill glides.
    battery_fill: Spring,
    /// Charger celebration currently on screen.
    charge: Option<ChargeBurst>,
    /// Last celebration, kept for drawing while it fades out.
    charge_display: Option<ChargeBurst>,
    /// 0..1 fade of the celebration; the collapsed content crossfades with it.
    charge_t: Spring,
    minute: u16,
    mascot: Mascot,
    mascot_enabled: bool,
    mascot_last: Instant,
    waker: Waker,
    minimal: bool,
    updates_enabled: bool,
    update_countdown: u32,
    disabled: Vec<String>,
    /// Index of the page whose live activity the collapsed notch shows.
    activity: Option<usize>,
    peeks: VecDeque<Peek>,
    /// The peek currently on screen (None once its time is up).
    peek: Option<Peek>,
    /// Last shown peek, kept for drawing while it fades out.
    peek_display: Option<Peek>,
    /// True while an OLE drag (files or a link) is over the notch.
    dragging: bool,
    /// True while a page asks to stay in view (`Page::keep_open`, e.g. a live match).
    pinned: bool,
    /// Page index of the Overview card under the cursor.
    card_hover: Option<usize>,
        /// Horizontal wheel notches accumulated for the current swipe gesture.
    swipe_acc: f32,
    /// When the last swipe step happened (for the cooldown and reset).
    swipe_at: Option<Instant>,
    /// Downward wheel notches accumulated for the "open Controls" gesture.
    wheel_down: f32,
    /// Upward wheel notches accumulated for closing Controls again.
    wheel_up: f32,
    /// When the last wheel notch arrived.
    wheel_at: Option<Instant>,
    /// Page to restore when the upward gesture closes Controls again.
    controls_return: Option<usize>,
    /// True while the Ctrl+Tab hotkeys are registered.
    hotkeys: bool,
    desktop_clock: Option<DesktopClock>,
    /// Index into `BACKGROUNDS` of the chosen expanded background.
    background: usize,
    /// False until the user picked a background: the Overview then shows the
    /// one-time style picker instead of the cards.
    background_chosen: bool,
    /// Style tile under the cursor in the picker (previewed live).
    background_preview: Option<usize>,
    /// Index into `SIZE_OPTIONS` of the chosen notch size.
    size: usize,
    /// Size pill under the cursor in the picker.
    size_hover: Option<usize>,
    /// Pixel size of the current composition window (for DPI/size changes).
    win_px: (i32, i32),
    /// True while the picker was reopened from the Overview's style button.
    picker_open: bool,
    /// Page ids of the Overview cards in order (`None` = `DEFAULT_CARDS`).
    overview_cards: Option<Vec<String>>,
    /// Per-feature size multipliers for Overview cards (`size_<id>`, default 1.0).
    card_scales: Vec<(String, f32)>,
    /// True while the Overview shows the card editor instead of the cards.
    card_editing: bool,
    /// Editor chip under the cursor: (page index, cursor on its "move left" zone).
    chip_hover: Option<(usize, bool)>,
    /// Quick-settings control panel (overlay on the Overview).
    controls: crate::controls::Controls,
}

/// The Overview page itself has no content: the shell draws the other pages' cards.
struct OverviewPage;

impl Page for OverviewPage {
    fn title(&self) -> String {
        "Overview".to_string()
    }

    fn draw(&mut self, _ctx: &mut DrawCtx, _area: Rect) {}
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static PLACEMENT_PENDING: Cell<bool> = const { Cell::new(false) };
}

impl App {
    /// Scale of the current notch size profile (1.0 = the original Ada size).
    fn size_scale(&self) -> f32 {
        SIZE_SCALES.get(self.size).copied().unwrap_or(1.0)
    }

    /// Width of the composition window; it follows the notch size so the
    /// transparent window never grows more than it has to.
    fn window_w(&self) -> f32 {
        theme::WINDOW_W * self.size_scale()
    }

    /// Collapsed notch size for the current settings (minimal or normal).
    fn collapsed(&self) -> (f32, f32) {
        let k = self.size_scale();
        if self.minimal {
            (theme::MINIMAL_W * k, theme::MINIMAL_H * k)
        } else {
            (theme::COLLAPSED_W * k, theme::COLLAPSED_H * k)
        }
    }

    /// Panel rectangle in window DIPs for the current expansion.
    fn panel(&self) -> Rect {
        let (w, h) = (self.width.value.max(1.0), self.height.value.max(1.0));
        Rect::new((self.window_w() - w) / 2.0, 0.0, w, h)
    }

    /// Height-based expansion (0 collapsed .. 1 expanded) used for the corner
    /// radii. The size setting scales both ends.
    fn height_t(&self) -> f32 {
        let k = self.size_scale();
        let collapsed = theme::COLLAPSED_H * k;
        let expanded = theme::EXPANDED_H * k;
        ((self.height.value - collapsed) / (expanded - collapsed)).clamp(0.0, 1.0)
    }

    /// Picks the notch size for the current state and animates toward it.
    fn update_targets(&mut self) {
        let k = self.size_scale();
        let (w, h) = if self.expand.target > 0.5 {
            (self.expanded_w(), self.expanded_h())
        } else if self.charge.is_some() {
            (theme::CHARGE_W, theme::CHARGE_H)
        } else if self.peek.is_some() {
            (theme::PEEK_W, theme::PEEK_H)
        } else {
            let (bw, bh) = self.collapsed();
            match self.activity.and_then(|i| self.pages.get(i)).and_then(|p| p.activity()) {
                Some(a) => (a.width.max(bw), theme::COLLAPSED_H * k),
                None => (bw, bh),
            }
        };
        let peek = if self.peek.is_some() && self.expand.target < 0.5 { 1.0 } else { 0.0 };
        if self.width.target != w || self.height.target != h || self.peek_t.target != peek {
            self.width.target = w;
            self.height.target = h;
            self.peek_t.target = peek;
            self.start_animation();
        }
    }

    /// Re-evaluates which page's live activity to show.
    fn refresh_activity(&mut self) {
        self.activity = self
            .pages
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.activity().map(|a| (i, a.priority)))
            .max_by_key(|&(_, priority)| priority)
            .map(|(i, _)| i);
        self.update_pin();
        self.update_targets();
        if self.activity_animating() {
            self.start_animation();
        }
    }

    /// Follows `Page::keep_open`: switch to that page and stay expanded while it
    /// asks, then collapse unless the user is still on the notch.
    fn update_pin(&mut self) {
        let want = self.pages.iter().position(|p| p.keep_open());
        match (want, self.pinned) {
            (Some(i), false) => {
                self.pinned = true;
                // Don't pull the page away from under someone typing.
                if !self.keyboard {
                    self.go_to(i);
                }
                self.set_expanded(true);
            }
            (None, true) => {
                self.pinned = false;
                // Peeks that queued up while expanded are stale (e.g. goals already
                // seen on the scoreboard); keep only the latest, such as "Full time".
                while self.peeks.len() > 1 {
                    self.peeks.pop_front();
                }
                if !self.hovering && !self.keyboard && !self.dragging && !self.cursor_inside() {
                    self.set_expanded(false);
                }
            }
            _ => {}
        }
    }

    fn activity_animating(&self) -> bool {
        self.expand.target < 0.5 && self.activity.is_some_and(|i| self.pages[i].activity_animating())
    }

    fn show_next_peek(&mut self) {
        // While the cursor is on the notch the user is using it: queued peeks
        // wait until they leave instead of holding the notch collapsed.
        if self.peek.is_some() || self.expand.target > 0.5 || self.charge.is_some() || self.hovering {
            return;
        }
        if let Some(p) = self.peeks.pop_front() {
            let ms = (p.seconds.clamp(1.0, 30.0) * 1000.0) as u32;
            self.peek_display = Some(p.clone());
            self.peek = Some(p);
            unsafe {
                SetTimer(self.hwnd, TIMER_PEEK, ms, None);
            }
            self.update_targets();
        }
    }

    fn on_peek_timer(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_PEEK);
        }
        self.peek = None;
        self.update_targets();
        // Hovering a peek no longer opens the notch (so the peek stays
        // clickable); once it is gone with the cursor still there, open up.
        if self.hovering && self.cursor_inside() {
            self.set_expanded(true);
        }
        self.show_next_peek();
    }

    /// True while a peek fills the collapsed notch.
    fn peek_visible(&self) -> bool {
        self.peek.is_some() && self.expand.target < 0.5
    }

    /// A click on a peek: opens the app behind it (a notification), or the
    /// notch itself for peeks that have nothing to open.
    fn on_peek_click(&mut self, pt: Point) -> bool {
        if !self.peek_visible() || !self.panel().contains(pt) {
            return false;
        }
        let action = self.peek.as_ref().and_then(|p| p.action.clone());
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_PEEK);
        }
        self.peek = None;
        self.update_targets();
        self.show_next_peek();
        self.start_animation();
        match action {
            // A failed open still opens the notch, so the click is never silent.
            Some(PeekAction::OpenApp(app_id)) if !ada_core::pages::notifications::open_app(&app_id) => self.set_expanded(true),
            Some(PeekAction::OpenApp(_)) => {}
            None => self.set_expanded(true),
        }
        true
    }

    fn on_commands(&mut self) {
        for cmd in worker::drain_commands() {
            match cmd {
                ShellCmd::Peek(p) => self.peeks.push_back(p),
                ShellCmd::ReloadSettings => self.reload_settings(),
            }
        }
        self.show_next_peek();
    }

    /// Applies settings.txt to the window and its pages.
    fn reload_settings(&mut self) {
        let settings = store::read_kv(SETTINGS_FILE);
        let first_load = self.pages.is_empty();
        self.mascot_enabled = settings.get("mascot").map_or(true, |v| v != "0");
        self.minimal = settings.get("minimal").is_some_and(|v| v == "1");
        self.updates_enabled = settings.get("updates").map_or(true, |v| v != "0");
        let bg = settings.get(BG_KEY).map(String::as_str);
        self.background_chosen = bg.is_some();
        self.background = BACKGROUNDS
            .iter()
            .position(|(v, _, _)| Some(*v) == bg)
            .or_else(|| BACKGROUNDS.iter().position(|(v, _, _)| *v == BG_DEFAULT))
            .unwrap_or(0);
        self.background_preview = None;
        self.picker_open = false;
        self.size_hover = None;
        let old_size = self.size;
        self.size = settings
            .get(SIZE_KEY)
            .and_then(|v| SIZE_OPTIONS.iter().position(|(key, _)| key == v))
            .unwrap_or_else(|| SIZE_OPTIONS.iter().position(|(key, _)| *key == SIZE_DEFAULT).unwrap_or(0));
        let size_changed = self.size != old_size;
        self.overview_cards = settings
            .get(CARDS_KEY)
            .map(|v| v.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect());
        // per-feature Overview card size (`size_<id>`, default 1.0, clamped 0.6..1.8)
        self.card_scales = pages::ALL_FEATURES
            .iter()
            .map(|f| (f.id.to_string(), crate::settings_window::feature_size(&settings, f.id)))
            .collect();
        let want_clock = settings.get("desktopclock").is_some_and(|v| v == "1");
        if want_clock && self.desktop_clock.is_none() {
            self.desktop_clock = DesktopClock::new().ok();
        } else if !want_clock {
            self.desktop_clock = None;
        }
        unsafe {
            if settings.get("nocapture").map_or(true, |v| v != "0") {
                if SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() {
                    let _ = SetWindowDisplayAffinity(self.hwnd, WDA_MONITOR);
                }
            } else {
                let _ = SetWindowDisplayAffinity(self.hwnd, WDA_NONE);
            }
        }
        let disabled: Vec<String> = settings
            .get(pages::DISABLED_KEY)
            .map(|v| v.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
            .unwrap_or_else(|| DEFAULT_DISABLED.iter().map(|s| s.to_string()).collect());
        if disabled != self.disabled || first_load {
            let current_id = self.page_ids.get(self.current).copied();
            self.disabled = disabled;
            let off = self.disabled.clone();
            let old: Vec<(&'static str, Box<dyn Page>)> = self.page_ids.drain(..).zip(self.pages.drain(..)).collect();
            let ordered_features: Vec<pages::Feature> = crate::settings_window::ordered_ids(&settings)
                .into_iter()
                .filter_map(|id| pages::ALL_FEATURES.iter().find(|f| f.id == id).copied())
                .collect();
            let (mut ids, mut built): (Vec<_>, Vec<_>) =
                pages::build(self.waker, &ordered_features, ADA_FLAGS, ADA_CHOICES, |id| !off.iter().any(|x| x == id), old)
                    .into_iter()
                    .unzip();
            if built.iter().any(|p| p.card_accent().is_some()) {
                ids.insert(0, OVERVIEW_ID);
                built.insert(0, Box::new(OverviewPage) as Box<dyn Page>);
            }
            self.page_ids = ids;
            self.pages = built;
            self.card_hover = None;
            // Stay on the same page if it still exists.
            self.current = current_id
                .and_then(|id| self.page_ids.iter().position(|x| *x == id))
                .unwrap_or(0)
                .min(self.pages.len() - 1);
            // Keep keyboard capture while a text field is still active on the
            // current page; rebuilding pages must not silently kill typing.
            self.keyboard = self.pages.get(self.current).is_some_and(|p| p.editing());
        }
        self.refresh_activity();
        self.update_targets();
        let monitor = settings.get("monitor");
        let monitor_changed = self.monitor.as_ref() != monitor;
        if monitor_changed {
            self.monitor = monitor.cloned();
        }
        if first_load {
            return;
        }
        if monitor_changed || size_changed {
            self.place_window();
        } else if !self.animating {
            self.redraw();
        }
    }

    fn set_setting(&mut self, key: &str, value: &str) {
        if store::update_kv(SETTINGS_FILE, |settings| {
            settings.insert(key.to_string(), value.to_string());
        }).is_ok() {
            self.reload_settings();
            // A changed notch size (or the picker closing) moves both the
            // panel and the window, so let the springs catch up.
            self.start_animation();
        }
    }

    fn on_overview(&self) -> bool {
        self.page_ids.get(self.current) == Some(&OVERVIEW_ID)
    }

    /// Expanded panel width for the current page (the Overview and the
    /// Controls panel are wider).
    fn expanded_w(&self) -> f32 {
        let base = if self.on_overview() {
            if self.controls.is_open() {
                theme::CONTROL_W
            } else {
                theme::OVERVIEW_W
            }
        } else if self.page_ids.get(self.current).copied() == Some("system") {
            // The system dashboard keeps three columns: gauges, sparkline, specs.
            theme::SYSTEM_W
        } else if self.page_ids.get(self.current).copied() == Some("football") {
            // Hero match + five-row Next 5 / Last 5 lists need the room.
            theme::FOOTBALL_W
        } else {
            theme::EXPANDED_W
        };
        base * self.size_scale()
    }

    /// Expanded panel height: taller for the Controls panel, the look picker
    /// and the Notifications list, which need the room.
    fn expanded_h(&self) -> f32 {
        let base = if self.on_overview() {
            if self.controls.is_open() {
                theme::CONTROL_H
            } else if self.picker_visible() {
                theme::PICKER_H
            } else {
                theme::EXPANDED_H
            }
        } else if self.page_ids.get(self.current).copied() == Some("notifications") {
            theme::NOTIFICATIONS_H
        } else if self.page_ids.get(self.current).copied() == Some("football") {
            theme::FOOTBALL_H
        } else {
            theme::EXPANDED_H
        };
        base * self.size_scale()
    }

    /// One square per page for the icon row, centered in the expanded panel.
    /// Narrower slots when many pages are enabled so the row always fits, and
    /// both the row and the icons follow the notch size.
    fn icon_rects(&self) -> Vec<Rect> {
        let p = self.expanded_panel();
        let k = self.size_scale();
        let n = self.pages.len();
        if n == 0 {
            return Vec::new();
        }
        let slot = ((p.w - 2.0 * theme::CARD_INSET) / n as f32).min(theme::ICON_SLOT * k).max(1.0);
        let total = slot * n as f32;
        let cy = self.panel().bottom() - theme::BODY_MARGIN_B * k / 2.0;
        let box_w = (slot - 2.0 * k).min(theme::ICON_BOX * k).max(6.0);
        (0..n)
            .map(|i| {
                let cx = p.center().x - total / 2.0 + (i as f32 + 0.5) * slot;
                Rect::new(cx - box_w / 2.0, cy - box_w / 2.0, box_w, box_w)
            })
            .collect()
    }

    /// The floating capsule behind the page icons (the macOS-style dock).
    fn icon_dock_rect(&self) -> Option<Rect> {
        let icons = self.icon_rects();
        let first = *icons.first()?;
        let last = *icons.last()?;
        let k = self.size_scale();
        let slot = if icons.len() > 1 {
            icons[1].center().x - first.center().x
        } else {
            theme::ICON_SLOT * k
        };
        let pad = theme::DOCK_PAD * k;
        let h = theme::DOCK_H * k;
        let cy = first.center().y;
        let panel = self.expanded_panel();
        let left = (first.center().x - slot / 2.0 - pad).max(panel.x + 10.0);
        let right = (last.center().x + slot / 2.0 + pad).min(panel.right() - 10.0);
        Some(Rect::new(left, cy - h / 2.0, (right - left).max(1.0), h))
    }

    /// Cursor in window DIPs, but only while it is over the expanded panel.
    fn icon_cursor(&self) -> Option<Point> {
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() || !ScreenToClient(self.hwnd, &mut pt).as_bool() {
                return None;
            }
        }
        let p = Point { x: pt.x as f32 / self.scale, y: pt.y as f32 / self.scale };
        self.panel().contains(p).then_some(p)
    }

    /// Per-icon magnification from the cursor's distance to the dock (the
    /// macOS dock effect): the icon under the cursor grows, neighbours a little.
    fn icon_scales(&self, icons: &[Rect], cursor: Option<Point>) -> Vec<f32> {
        let Some(pt) = cursor else { return vec![1.0; icons.len()] };
        let k = self.size_scale();
        let slot = if icons.len() > 1 {
            (icons[1].center().x - icons[0].center().x).abs()
        } else {
            theme::ICON_SLOT * k
        };
        let cy = icons.first().map(|r| r.center().y).unwrap_or(0.0);
        let vy = (1.0 - (pt.y - cy).abs() / (theme::DOCK_H * k * 1.8)).clamp(0.0, 1.0);
        icons
            .iter()
            .map(|r| {
                let fx = (1.0 - (pt.x - r.center().x).abs() / (slot * 1.5)).clamp(0.0, 1.0);
                1.0 + 0.38 * smoothstep(fx * vy)
            })
            .collect()
    }

    fn place_window(&mut self) {
        let monitors = monitors();
        if let Some(monitor) = selected_monitor(&monitors, self.monitor.as_deref()) {
            let mut dpi_x = 0;
            let mut dpi_y = 0;
            unsafe {
                let dpi = GetDpiForMonitor(monitor.handle, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
                let scale = if dpi.is_ok() && dpi_x != 0 { dpi_x as f32 / 96.0 } else { self.scale };
                let want = window_size(scale, self.size_scale());
                let replacement = if scale != self.scale || want != self.win_px {
                    create_gfx(self.hwnd, want.0, want.1, scale).ok()
                } else {
                    None
                };
                let (px_w, px_h) = if replacement.is_some() { want } else { self.win_px };
                let rect = monitor.rect;
                let x = rect.left + (rect.right - rect.left - px_w) / 2 + dev_offset_x();
                let moved = SetWindowPos(self.hwnd, None, x, rect.top, px_w, px_h, SWP_NOACTIVATE | SWP_NOZORDER);
                if let Some((hwnd, gfx)) = replacement {
                    if moved.is_ok() {
                        let old_hwnd = std::mem::replace(&mut self.gfx_hwnd, hwnd);
                        self.gfx = gfx;
                        self.scale = scale;
                        self.win_px = want;
                        self.last_region = (0, 0, 0);
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let _ = DestroyWindow(old_hwnd);
                    } else {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
        }
        self.update_region();
        self.redraw();
    }

    /// The fully expanded panel, used to lay out expanded content.
    fn expanded_panel(&self) -> Rect {
        let w = self.expanded_w();
        Rect::new((self.window_w() - w) / 2.0, 0.0, w, self.expanded_h())
    }

    fn body(&self) -> Rect {
        let p = self.expanded_panel();
        let k = self.size_scale();
        let margin = theme::BODY_MARGIN_B * k;
        // Full-height views (the picker and Notifications) use every pixel
        // between the header and the icon row; the others keep their design
        // height and are vertically centered, so a larger notch adds breathing
        // room without stretching their layouts.
        let tall = self.picker_visible()
            || self.page_ids.get(self.current).copied() == Some("notifications")
            || self.page_ids.get(self.current).copied() == Some("football");
        let design = if self.controls.is_open() {
            (theme::CONTROL_H - theme::BODY.y - theme::BODY_MARGIN_B).max(0.0)
        } else {
            theme::BODY.h
        };
        let avail_h = (p.h - theme::BODY.y - margin).max(0.0);
        let (h, y) = if tall {
            (avail_h, theme::BODY.y)
        } else {
            let h = design.min(avail_h);
            (h, theme::BODY.y + (avail_h - h) / 2.0)
        };
        let inset = if self.on_overview() { theme::CARD_INSET } else { theme::BODY.x };
        Rect::new(p.x + inset, p.y + y, p.w - 2.0 * inset, h)
    }

    /// Page indices of the Overview cards in the user's order (enabled pages
    /// that have a card, at most `MAX_CARDS`).
    fn selected_cards(&self) -> Vec<usize> {
        let ids: Vec<&str> = match &self.overview_cards {
            Some(list) => list.iter().map(String::as_str).collect(),
            None => DEFAULT_CARDS.to_vec(),
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(i) = self.page_ids.iter().position(|x| *x == id) {
                if self.pages[i].card_accent().is_some() && !out.contains(&i) {
                    out.push(i);
                }
            }
        }
        out.truncate(MAX_CARDS);
        out
    }

    /// Saves a new card list (page indices in order).
    fn save_cards(&mut self, cards: &[usize]) {
        let value = cards.iter().map(|&i| self.page_ids[i]).collect::<Vec<_>>().join(",");
        // An empty value still counts as "chosen" (no cards), unlike a missing key.
        self.set_setting(CARDS_KEY, if value.is_empty() { "-" } else { &value });
    }

    /// Overview cards: (page index, card rect) in display order, scaled to fit the body.
    fn card_layout(&self) -> Vec<(usize, Rect)> {
        let cards: Vec<(usize, f32)> = self
            .selected_cards()
            .into_iter()
            .map(|i| {
                let w = CARD_WIDTHS.iter().find(|(id, _)| *id == self.page_ids[i]).map_or(OTHER_CARD_W, |(_, w)| *w);
                (i, w)
            })
            .collect();
        if cards.is_empty() {
            return Vec::new();
        }
        let body = self.body();
        let gaps = theme::CARD_GAP * (cards.len() as f32 - 1.0);
        let total: f32 = cards.iter().map(|(_, w)| w).sum();
        let k = ((body.w - gaps) / total).max(0.0);
        let mut x = body.x;
        cards
            .into_iter()
            .map(|(i, w)| {
                let r = Rect::new(x, body.y, w * k, body.h);
                x += w * k + theme::CARD_GAP;
                (i, r)
            })
            .collect()
    }

    /// Mouse input on the Overview: hover and clicks go to the card under the
    /// cursor (a click the card doesn't handle opens its page); the wheel
    /// switches pages.
    /// The background picker replaces the Overview cards until a style is
    /// chosen, and again while reopened from the style button.
    fn picker_visible(&self) -> bool {
        self.on_overview() && (!self.background_chosen || self.picker_open)
    }

    /// Round "style" button at the Overview header's right end.
    fn style_button(&self) -> Rect {
        let p = self.expanded_panel();
        Rect::new(p.right() - 14.0 - 24.0, (theme::HEADER_H - 22.0) / 2.0 + 1.0, 24.0, 22.0)
    }

    /// "Edit cards" button, left of the style button.
    fn edit_button(&self) -> Rect {
        self.style_button().offset(-30.0, 0.0)
    }

    /// Quick-settings (control panel) button, left of the edit button.
    fn controls_button(&self) -> Rect {
        self.edit_button().offset(-30.0, 0.0)
    }

    fn editor_visible(&self) -> bool {
        self.on_overview() && self.card_editing && !self.picker_visible()
    }

    /// Card editor chips: every enabled page that has a card, in page order.
    fn editor_chips(&self) -> Vec<Chip> {
        let body = self.body();
        let selected = self.selected_cards();
        let per_row = (((body.w + CHIP_GAP) / (CHIP_W + CHIP_GAP)).floor() as usize).max(1);
        let candidates: Vec<usize> = (0..self.pages.len()).filter(|&i| self.pages[i].card_accent().is_some()).collect();
        let rows = candidates.len().div_ceil(per_row).max(1);
        let top = body.y + 18.0;
        candidates
            .iter()
            .enumerate()
            .map(|(n, &i)| {
                let (row, col) = (n / per_row, n % per_row);
                let in_row = if row + 1 == rows { candidates.len() - row * per_row } else { per_row };
                let row_w = in_row as f32 * CHIP_W + (in_row as f32 - 1.0) * CHIP_GAP;
                let x = body.center().x - row_w / 2.0 + col as f32 * (CHIP_W + CHIP_GAP);
                Chip {
                    page: i,
                    rect: Rect::new(x, top + row as f32 * (CHIP_H + CHIP_GAP), CHIP_W, CHIP_H),
                    title: self.pages[i].title(),
                    accent: self.pages[i].card_accent().unwrap_or(theme::ACCENT),
                    position: selected.iter().position(|&s| s == i),
                }
            })
            .collect()
    }

    /// Editor input: click a chip to add/remove its card, click a selected
    /// chip's arrow to move it one place left.
    fn editor_mouse(&mut self, ev: Mouse) -> bool {
        let pt = match ev {
            Mouse::Move(p) | Mouse::Down(p) => Some(p),
            Mouse::Leave => None,
            _ => return false,
        };
        let chips = self.editor_chips();
        let hit = pt.and_then(|p| {
            chips.iter().find(|c| c.rect.contains(p)).map(|c| {
                let on_move = c.position.is_some_and(|pos| pos > 0) && p.x >= c.rect.right() - CHIP_MOVE_W;
                (c.page, on_move)
            })
        });
        if let (Mouse::Down(_), Some((page, on_move))) = (ev, hit) {
            let mut cards = self.selected_cards();
            match cards.iter().position(|&i| i == page) {
                Some(pos) if on_move => cards.swap(pos, pos - 1),
                Some(pos) => {
                    cards.remove(pos);
                }
                None if cards.len() < MAX_CARDS => cards.push(page),
                None => return false,
            }
            self.save_cards(&cards);
            return true;
        }
        let changed = hit != self.chip_hover;
        self.chip_hover = hit;
        changed
    }

    /// Look picker: the background tiles and the notch size pills, relative to
    /// the picker's vertically centered group.
    fn picker_layout(&self) -> (Vec<(usize, Rect)>, Vec<(usize, Rect)>) {
        let body = self.body();
        let top = body.y + ((body.h - PICKER_GROUP_H) / 2.0).max(0.0);
        let row = |count: usize, w: f32, h: f32, y: f32| -> Vec<(usize, Rect)> {
            let total = w * count as f32 + PICKER_GAP * (count as f32 - 1.0);
            let x0 = body.center().x - total / 2.0;
            (0..count)
                .map(|i| (i, Rect::new(x0 + i as f32 * (w + PICKER_GAP), top + y, w, h)))
                .collect()
        };
        (
            row(BACKGROUNDS.len(), PICKER_TILE_W, PICKER_TILE_H, PICKER_TILE_Y),
            row(SIZE_OPTIONS.len(), PICKER_PILL_W, PICKER_PILL_H, PICKER_PILL_Y),
        )
    }

    /// Picker input: hovering a background previews it on the real panel, a
    /// click saves it; hovering or clicking a size pill picks a notch size.
    fn picker_mouse(&mut self, ev: Mouse) -> bool {
        let pt = match ev {
            Mouse::Move(p) | Mouse::Down(p) => Some(p),
            Mouse::Leave => None,
            _ => return false,
        };
        let (tiles, pills) = self.picker_layout();
        let bg_hit = pt.and_then(|p| tiles.into_iter().find(|(_, r)| r.contains(p)).map(|(i, _)| i));
        let size_hit = pt.and_then(|p| pills.into_iter().find(|(_, r)| r.contains(p)).map(|(i, _)| i));
        if let Mouse::Down(_) = ev {
            // A picker reopened from the palette button stays open so the
            // choices can be compared; the first-run one closes once a
            // background is chosen.
            let keep_open = self.picker_open;
            let choice = bg_hit
                .map(|i| (BG_KEY, BACKGROUNDS[i].0))
                .or_else(|| size_hit.map(|i| (SIZE_KEY, SIZE_OPTIONS[i].0)));
            if let Some((key, value)) = choice {
                self.set_setting(key, value);
                // `reload_settings` closes the picker; reopen it when the user
                // opened it explicitly from the palette button.
                self.picker_open = keep_open;
                self.update_targets();
                self.start_animation();
                return true;
            }
        }
        let changed = bg_hit != self.background_preview || size_hit != self.size_hover;
        self.background_preview = bg_hit;
        self.size_hover = size_hit;
        changed
    }

    fn overview_mouse(&mut self, ev: Mouse) -> bool {
        if self.controls.is_open() && !matches!(ev, Mouse::Wheel(..)) {
            return self.controls.on_mouse(ev, self.body());
        }
        if self.picker_visible() && !matches!(ev, Mouse::Wheel(..)) {
            return self.picker_mouse(ev);
        }
        if self.editor_visible() && !matches!(ev, Mouse::Wheel(..)) {
            return self.editor_mouse(ev);
        }
        let cards = self.card_layout();
        let pt = match ev {
            Mouse::Move(p) | Mouse::Down(p) | Mouse::Up(p) | Mouse::DoubleClick(p) | Mouse::Wheel(p, _) => Some(p),
            Mouse::Leave => None,
        };
        let hit = pt.and_then(|p| cards.iter().find(|(_, r)| r.contains(p)).copied());
        let mut redraw = false;
        let hover = hit.map(|(i, _)| i);
        if hover != self.card_hover {
            if let Some((old, r)) = self.card_hover.and_then(|o| cards.iter().find(|(i, _)| *i == o).copied()) {
                let _ = self.pages[old].on_card_mouse(Mouse::Leave, card_content(r));
            }
            self.card_hover = hover;
            redraw = true;
        }
        let Some((i, r)) = hit else { return redraw };
        match self.pages[i].on_card_mouse(ev, card_content(r)) {
            Some(changed) => redraw | changed,
            None => {
                if matches!(ev, Mouse::Down(_)) {
                    self.go_to(i);
                }
                redraw
            }
        }
    }

    /// Moves `step` pages forward/back, wrapping around.
    fn step_page(&mut self, step: isize) {
        let n = self.pages.len() as isize;
        if n > 0 {
            self.go_to((self.current as isize + step).rem_euclid(n) as usize);
        }
    }

    /// Ctrl+Tab hotkeys exist only while the cursor is on the notch, so other
    /// apps keep their own Ctrl+Tab the rest of the time.
    fn set_page_hotkeys(&mut self, on: bool) {
        if on == self.hotkeys {
            return;
        }
        self.hotkeys = on;
        unsafe {
            if on {
                let tab = VK_TAB.0 as u32;
                let _ = RegisterHotKey(self.hwnd, HOTKEY_NEXT, MOD_CONTROL | MOD_NOREPEAT, tab);
                let _ = RegisterHotKey(self.hwnd, HOTKEY_PREV, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, tab);
            } else {
                let _ = UnregisterHotKey(self.hwnd, HOTKEY_NEXT);
                let _ = UnregisterHotKey(self.hwnd, HOTKEY_PREV);
            }
        }
    }

    /// Two-finger trackpad swipe (horizontal wheel): one page step per gesture,
    /// on every page.
    fn on_swipe(&mut self, delta: f32) {
        if self.expand.target < 0.5 || self.keyboard {
            return;
        }
        let now = Instant::now();
        if let Some(at) = self.swipe_at {
            let since = now.duration_since(at);
            // Still part of the gesture that already stepped a page.
            if since < SWIPE_COOLDOWN {
                return;
            }
            if since > SWIPE_RESET {
                self.swipe_acc = 0.0;
            }
        }
        self.swipe_acc += delta;
        if self.swipe_acc.abs() < SWIPE_STEP {
            return;
        }
        let step = if self.swipe_acc * SWIPE_NEXT_SIGN > 0.0 { 1 } else { -1 };
        self.swipe_acc = 0.0;
        self.swipe_at = Some(now);
        self.step_page(step);
        if !self.animating {
            self.redraw();
        }
    }

    /// Pages whose content scrolls with the wheel keep it. The others treat a
    /// downward swipe/scroll as "open Controls", like a phone's quick settings.
    fn wheel_opens_controls(&self) -> bool {
        matches!(
            self.page_ids.get(self.current).copied(),
            Some("overview" | "system" | "focus" | "weather" | "football" | "claude" | "opencode")
        )
    }

    /// Opens the quick-settings Controls over the Overview from any page.
    fn open_controls_panel(&mut self) {
        if self.controls.is_open() {
            return;
        }
        let previous = self.current;
        if let Some(i) = self.page_ids.iter().position(|id| *id == OVERVIEW_ID) {
            if self.current != i {
                self.go_to(i);
            }
        }
        self.card_editing = false;
        self.picker_open = false;
        self.background_preview = None;
        self.controls.open_panel();
        self.controls_return = Some(previous);
        self.update_targets();
        self.start_animation();
    }

    /// Closes Controls and goes back to the page it was opened from.
    fn close_controls_to_previous(&mut self) {
        if !self.controls.is_open() {
            return;
        }
        let previous = self.controls_return.take();
        self.controls.close_panel();
        if let Some(i) = previous.filter(|i| *i < self.pages.len() && *i != self.current) {
            self.go_to(i);
            return;
        }
        self.update_targets();
        self.start_animation();
    }

    /// Wheel gesture over the notch on a page without its own scrolling: down
    /// opens the Controls panel, up closes it and restores the previous page
    /// (the gesture is symmetric, like a phone's quick-settings shade).
    /// Returns true when the wheel event was consumed.
    fn on_wheel_gesture(&mut self, delta: f32) -> bool {
        if delta == 0.0 {
            return false;
        }
        let now = Instant::now();
        if self.wheel_at.is_none_or(|at| now.duration_since(at) > SWIPE_RESET) {
            self.wheel_down = 0.0;
            self.wheel_up = 0.0;
        }
        self.wheel_at = Some(now);
        if delta < 0.0 {
            // A deliberate fast downward flick dismisses the notch instead of
            // opening Controls — a swipe-to-close gesture.
            if -delta >= COLLAPSE_FLICK && !self.controls.is_open() {
                self.wheel_down = 0.0;
                self.wheel_at = None;
                self.set_expanded(false);
                return true;
            }
            // Down: open Controls, once.
            self.wheel_up = 0.0;
            if self.controls.is_open() {
                self.wheel_down = 0.0;
                return false;
            }
            self.wheel_down -= delta;
            if self.wheel_down < WHEEL_OPEN_STEP {
                return false;
            }
            self.wheel_down = 0.0;
            self.wheel_at = None;
            self.open_controls_panel();
            return true;
        }
        // Up: close Controls and return to the page we came from.
        self.wheel_down = 0.0;
        if !self.controls.is_open() {
            return false;
        }
        self.wheel_up += delta;
        if self.wheel_up < WHEEL_OPEN_STEP {
            return false;
        }
        self.wheel_up = 0.0;
        self.wheel_at = None;
        self.close_controls_to_previous();
        true
    }

    /// Mouse wheel input through raw input, which (unlike `WM_MOUSEHWHEEL`) is
    /// delivered while the notch is not the active window. Only used while the
    /// cursor is on the notch, so it never steals another window's scrolling.
    fn on_raw_input(&mut self, lparam: LPARAM) {
        if !self.cursor_inside() {
            return;
        }
        let mut data = RAWINPUT::default();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let read = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as _),
                RID_INPUT,
                Some(&mut data as *mut _ as *mut _),
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if read == u32::MAX || data.header.dwType != RIM_TYPEMOUSE.0 {
            return;
        }
        let mouse = unsafe { data.data.mouse };
        let buttons = unsafe { mouse.Anonymous.Anonymous };
        if buttons.usButtonFlags & RI_MOUSE_HWHEEL as u16 == 0 {
            return;
        }
        let delta = buttons.usButtonData as i16 as f32 / WHEEL_DELTA as f32;
        debug_input("raw-hwheel", delta);
        self.on_swipe(delta);
    }

    fn on_hotkey(&mut self, id: i32) {
        if !self.is_expanded() || self.keyboard {
            return;
        }
        self.step_page(if id == HOTKEY_PREV { -1 } else { 1 });
        if !self.animating {
            self.redraw();
        }
    }

    fn is_expanded(&self) -> bool {
        self.expand.target > 0.5 && self.expand.value > 0.85
    }

    fn update_region(&mut self) {
        let p = self.panel();
        let (_, ear) = corner_radii(self.height_t());
        let s = self.scale;
        let left = ((p.x - ear - 1.0) * s).floor() as i32;
        let right = ((p.right() + ear + 1.0) * s).ceil() as i32;
        let bottom = ((p.bottom() + 1.0) * s).ceil() as i32;
        // SetWindowRgn makes DWM recompose the window; skip it when nothing changed
        // (ambient animations redraw every frame without resizing).
        if (left, right, bottom) == self.last_region {
            return;
        }
        self.last_region = (left, right, bottom);
        unsafe {
            let rgn = CreateRectRgn(left, 0, right, bottom);
            SetWindowRgn(self.hwnd, rgn, true);
        }
    }

    /// Runs the animation timer at `interval_ms` (re-arming it if the period changes).
    fn set_anim_interval(&mut self, interval_ms: u32) {
        if self.anim_interval != interval_ms {
            self.anim_interval = interval_ms;
            unsafe {
                SetTimer(self.hwnd, TIMER_ANIM, interval_ms, None);
            }
        }
    }

    /// Windows can drop a topmost window below normal windows (e.g. after an app
    /// leaves fullscreen or the shell restarts). Re-assert our place every tick,
    /// and step aside while a fullscreen app is in front.
    fn guard_z_order(&mut self) {
        let fullscreen = unsafe {
            matches!(
                SHQueryUserNotificationState(),
                Ok(QUNS_BUSY) | Ok(QUNS_RUNNING_D3D_FULL_SCREEN) | Ok(QUNS_PRESENTATION_MODE)
            )
        };
        if fullscreen != self.hidden_for_fullscreen {
            self.hidden_for_fullscreen = fullscreen;
            unsafe {
                let _ = ShowWindow(self.hwnd, if fullscreen { SW_HIDE } else { SW_SHOWNOACTIVATE });
            }
        }
        if !fullscreen {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
    }

    fn start_animation(&mut self) {
        if !self.animating {
            self.animating = true;
            self.last_frame = Instant::now();
        }
        self.set_anim_interval(1);
    }

    fn set_expanded(&mut self, expanded: bool) {
        let target = if expanded { 1.0 } else { 0.0 };
        if self.expand.target != target {
            self.expand.target = target;
            self.start_animation();
        }
        // The celebration is transient: opening the notch takes over from it.
        if expanded && self.charge.is_some() {
            self.end_charge();
        }
        self.update_targets();
        if !expanded {
            self.controls.close_panel();
            self.controls_return = None;
            self.picker_open = false;
            self.card_editing = false;
            self.background_preview = None;
            self.set_page_hotkeys(false);
            self.show_next_peek();
        }
    }

    /// Reads the battery and starts the plug-in celebration on a fresh charger
    /// connection. Called once a second and on WM_POWERBROADCAST, so the
    /// animation appears as soon as the cable goes in.
    fn refresh_battery(&mut self) {
        let battery = read_battery();
        let was_plugged = self.battery.plugged;
        let changed = battery != self.battery;
        self.battery = battery;
        self.battery_fill.target = battery_fraction(&battery);
        if battery.plugged && !was_plugged {
            self.start_charge();
        } else if !battery.plugged && self.charge.is_some() {
            self.end_charge();
        }
        if changed {
            self.start_animation();
        }
    }

    fn start_charge(&mut self) {
        // The panel and the typing notch own their space; don't fight them.
        if self.expand.target >= 0.5 || self.keyboard || self.minimal {
            return;
        }
        let Some(percent) = self.battery.percent else { return };
        let burst = ChargeBurst {
            started: Instant::now(),
            from: 0.0,
            to: percent as f32 / 100.0,
            percent,
        };
        self.charge_display = Some(burst);
        self.charge = Some(burst);
        self.charge_t.snap(0.0);
        self.charge_t.target = 1.0;
        self.update_targets();
        self.start_animation();
    }

    fn end_charge(&mut self) {
        if self.charge.take().is_none() {
            return;
        }
        self.charge_t.target = 0.0;
        self.update_targets();
        self.show_next_peek();
        self.start_animation();
    }

    /// Ends the celebration after `CHARGE_MS`; returns true while it runs.
    fn step_charge(&mut self) -> bool {
        let Some(started) = self.charge.as_ref().map(|c| c.started) else { return false };
        if started.elapsed().as_millis() >= CHARGE_MS as u128 {
            self.end_charge();
            return false;
        }
        true
    }

    fn go_to(&mut self, index: usize) {
        if index == self.current || index >= self.pages.len() {
            return;
        }
        let direction = if index > self.current { 1.0 } else { -1.0 };
        self.current = index;
        self.card_hover = None;
        self.controls.close_panel();
        self.controls_return = None;
        self.picker_open = false;
        self.card_editing = false;
        self.background_preview = None;
        self.page_shift.snap(direction);
        self.page_shift.target = 0.0;
        // The Overview is wider than the other pages.
        self.update_targets();
        self.start_animation();
    }

    fn step_animation(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().min(1.0 / 30.0);
        self.last_frame = now;
        let e = self.step_charge();
        let a = self.expand.step(dt)
            | self.width.step(dt)
            | self.height.step(dt)
            | self.peek_t.step(dt)
            | self.charge_t.step(dt)
            | self.battery_fill.step(dt);
        let b = self.page_shift.step(dt);
        let c = self.step_mascot();
        let d = self.activity_animating();
        self.update_region();
        self.redraw();
        if !a && !b && !c && !d && !e {
            self.animating = false;
            self.anim_interval = 0;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_ANIM);
            }
        } else if !a && !b && !e {
            // Only ambient animation left: 30 fps is plenty and saves CPU.
            self.set_anim_interval(33);
        }
    }

    fn redraw(&mut self) {
        let panel = self.panel();
        let t = self.expand.value;
        let ht = self.height_t();
        let peek_t = self.peek_t.value;
        let activity = self.activity;
        let minimal = self.minimal;
        let peek = self.peek_display.as_ref();
        let expanded_panel = self.expanded_panel();
        let body = self.body();
        let page_shift = self.page_shift.value;
        let battery = &self.battery;
        let battery_fill = self.battery_fill.value.clamp(0.0, 1.0);
        let charge_t = self.charge_t.value.clamp(0.0, 1.0);
        let charge = self.charge_display.as_ref().filter(|_| charge_t > 0.01);
        let current = self.current;
        let title = if self.controls.is_open() { "Controls".to_string() } else { self.pages[current].title() };
        let overview = self.on_overview();
        let cards = if overview { self.card_layout() } else { Vec::new() };
        let card_hover = self.card_hover;
        let calendar = self.page_ids.iter().position(|x| *x == "calendar");
        let weather = self.page_ids.iter().position(|x| *x == "weather");
        let picker = self.picker_visible();
        let style_button = overview.then(|| self.style_button());
        let edit_button = overview.then(|| self.edit_button());
        let icons = self.icon_rects();
        let icon_glyphs: Vec<(&'static str, bool)> = self.page_ids.iter().map(|id| page_icon(id)).collect();
        let icon_pt = self.icon_cursor();
        let icon_scale = self.icon_scales(&icons, icon_pt);
        let icon_dock = self.icon_dock_rect();
        let controls_open = overview && self.controls.is_open();
        let controls = &self.controls;
        let controls_button = self.controls_button();
        let editing = self.editor_visible();
        let chips = if editing { self.editor_chips() } else { Vec::new() };
        let chip_hover = self.chip_hover;
        // The calendar card shows the weather in its corner unless weather has its own card.
        let weather_has_card = weather.is_some_and(|w| cards.iter().any(|(i, _)| *i == w));
        let (picker_tiles, picker_sizes) = if picker { self.picker_layout() } else { (Vec::new(), Vec::new()) };
        let shown_bg = self.background_preview.unwrap_or(self.background);
        let shown_size = self.size;
        let size_hover = self.size_hover;
        let k = self.size_scale();
        // Solid while collapsed, fading to the chosen opacity as the panel opens.
        let bg_alpha = 1.0 + (BACKGROUNDS[shown_bg].2 - 1.0) * t.clamp(0.0, 1.0);
        let mascot = &self.mascot;
        let pages = &mut self.pages;

        let _ = self.gfx.frame(|ctx| {
            let (bottom, ear) = corner_radii(ht);
            ctx.fill_notch(panel, bottom, ear, theme::BG.with_alpha(bg_alpha));

            let st = unsafe { GetLocalTime() };
            let clock = format!("{:02}:{:02}", st.wHour, st.wMinute);

            // Idle content clears out quickly for the charger celebration so the
            // clock never ghosts through the "Charging" text.
            let collapsed_alpha = (1.0 - t / 0.45).clamp(0.0, 1.0)
                * (1.0 - peek_t / 0.45).clamp(0.0, 1.0)
                * (1.0 - smoothstep(charge_t / 0.55)).clamp(0.0, 1.0);
            if collapsed_alpha > 0.01 {
                ctx.push_clip(panel);
                ctx.opacity = collapsed_alpha;
                if let Some(i) = activity {
                    pages[i].draw_activity(ctx, panel);
                } else {
                    mascot.draw(ctx, panel);
                    if !minimal {
                        ctx.opacity = collapsed_alpha * (1.0 - mascot.visibility());
                        if battery.percent.is_some() {
                            draw_battery(ctx, Point { x: panel.x + 22.0, y: panel.h / 2.0 }, battery, battery_fill, 1.0, 1.0);
                        }
                        ctx.text(&clock, panel, TextStyle::new(13.5, Weight::Bold, theme::TEXT).align(Align::Center));
                    }
                }
                ctx.pop_clip();
            }

            if let (Some(p), true) = (peek, peek_t > 0.4 && t < 0.5 && charge_t < 0.05) {
                ctx.push_clip(panel);
                ctx.opacity = ((peek_t - 0.4) / 0.6).clamp(0.0, 1.0) * (1.0 - t * 2.0).clamp(0.0, 1.0);
                draw_peek(ctx, panel, p);
                ctx.pop_clip();
            }

            // Charger plug-in celebration, on top of the idle content.
            if let Some(burst) = charge {
                if t < 0.5 {
                    ctx.push_clip(panel);
                    draw_charge(ctx, panel, burst, charge_t);
                    ctx.pop_clip();
                }
            }

            if t > 0.55 {
                ctx.push_clip(panel);
                let alpha = ((t - 0.55) / 0.45).clamp(0.0, 1.0);
                ctx.opacity = alpha;
                let p = expanded_panel;
                let header = Rect::new(p.x, 0.0, p.w, theme::HEADER_H);

                ctx.text(&title, Rect::new(p.x + 14.0, 0.0, 110.0, theme::HEADER_H), TextStyle::new(14.5, Weight::Bold, theme::TEXT));

                let date = format!(
                    "{} {} {} {}",
                    DAYS[st.wDayOfWeek as usize % 7],
                    st.wDay,
                    MONTHS[(st.wMonth as usize).saturating_sub(1) % 12],
                    st.wYear
                );
                let date_style = TextStyle::new(12.5, Weight::Regular, theme::TEXT);
                let clock_style = TextStyle::new(13.5, Weight::Bold, theme::TEXT);
                let pct_style = TextStyle::new(11.5, Weight::Semibold, battery_color(battery));
                let date_w = ctx.measure_text(&date, &date_style);
                let clock_w = ctx.measure_text(&clock, &clock_style);
                let percent = battery.percent.map(|p| format!("{p}%"));
                let pct_w = percent.as_ref().map_or(0.0, |text| ctx.measure_text(text, &pct_style));
                let mut group_w = date_w + 10.0 + clock_w;
                if percent.is_some() {
                    group_w += 26.0 + 5.0 + pct_w + 10.0;
                }
                let mut x = header.center().x - group_w / 2.0;
                if let Some(text) = &percent {
                    draw_battery(ctx, Point { x: x + 13.0, y: header.h / 2.0 }, battery, battery_fill, 1.0, 1.0);
                    x += 26.0 + 5.0;
                    ctx.text(text, Rect::new(x, 0.0, pct_w + 2.0, header.h), pct_style);
                    x += pct_w + 10.0;
                }
                ctx.text(&date, Rect::new(x, 0.0, date_w + 2.0, header.h), date_style);
                x += date_w + 10.0;
                ctx.text(&clock, Rect::new(x, 0.0, clock_w + 2.0, header.h), clock_style);

                // Overview: shortcut-hint panel, left of the controls button.
                if overview && !controls_open && !editing && !picker {
                    let hint = "Swipe ⇠⇢ pages · ⇩ Controls · Ctrl+Tab";
                    let hint_style = TextStyle::new(10.0, Weight::Regular, theme::TEXT_FAINT);
                    let hint_w = ctx.measure_text(hint, &hint_style);
                    let hint_h = 18.0;
                    let hint_rect = Rect::new(
                        controls_button.x - hint_w - 14.0,
                        (theme::HEADER_H - hint_h) / 2.0 + 1.0,
                        hint_w + 10.0,
                        hint_h,
                    );
                    ctx.fill_rect(hint_rect, hint_h / 2.0, theme::CARD.with_alpha(0.35));
                    ctx.text(hint, hint_rect, hint_style.align(Align::Center));
                }

                // Overview: quick-settings (control panel) button, left of the pencil.
                if overview {
                    let b = controls_button;
                    let fill = if controls_open { theme::CARD_HOVER } else { theme::CARD };
                    ctx.fill_rect(b, b.h / 2.0, fill);
                    ctx.text("\u{E9E9}", b, TextStyle::icon(11.0, theme::TEXT));
                }
                // Overview: style (background) button at the top-right.
                if let Some(b) = style_button {
                    let fill = if picker { theme::CARD_HOVER } else { theme::CARD };
                    ctx.fill_rect(b, b.h / 2.0, fill);
                    ctx.text("\u{E790}", b, TextStyle::icon(11.0, theme::TEXT));
                }
                if let Some(b) = edit_button {
                    let fill = if editing { theme::CARD_HOVER } else { theme::CARD };
                    ctx.fill_rect(b, b.h / 2.0, fill);
                    ctx.text("\u{E70F}", b, TextStyle::icon(11.0, theme::TEXT));
                }

                // Arrows (the Overview uses the wheel, dots and card clicks instead).
                let cy = body.center().y;
                let arrows = [(p.x + theme::ARROW_INSET, "\u{E76B}"), (p.right() - theme::ARROW_INSET, "\u{E76C}")];
                for (cx, glyph) in arrows.into_iter().filter(|_| !overview) {
                    let c = Point { x: cx, y: cy };
                    ctx.fill_circle(c, theme::ARROW_RADIUS, theme::CARD_HOVER);
                    let r = Rect::new(cx - 10.0, cy - 10.0, 20.0, 20.0);
                    ctx.text(glyph, r, TextStyle::icon(9.0, theme::TEXT));
                }

                // Page icons in a floating macOS-style dock: a translucent
                // capsule, hover magnification and a running-page dot.
                if let Some(dock) = icon_dock {
                    let radius = dock.h / 2.0;
                    ctx.fill_rect_gradient(
                        dock,
                        radius,
                        Point { x: dock.x, y: dock.y },
                        Point { x: dock.x, y: dock.bottom() },
                        &[
                            (0.0, Color::rgba(1.0, 1.0, 1.0, 0.16)),
                            (1.0, Color::rgba(1.0, 1.0, 1.0, 0.05)),
                        ],
                    );
                    ctx.stroke_rect(dock, radius, Color::rgba(1.0, 1.0, 1.0, 0.12), 1.0, false);
                }
                for (i, r) in icons.iter().enumerate() {
                    let Some(&(glyph, emoji)) = icon_glyphs.get(i) else { continue };
                    let active = i == current;
                    let scale = icon_scale.get(i).copied().unwrap_or(1.0);
                    let hover = ((scale - 1.0) / 0.38).clamp(0.0, 1.0);
                    let c = r.center();
                    if active || hover > 0.02 {
                        // Soft highlight; the current page keeps a faint one.
                        let alpha = (if active { 0.07 } else { 0.0 } + hover * 0.13).min(0.22);
                        ctx.fill_rect(
                            Rect::new(c.x - 8.0 * k, c.y - 8.0 * k, 16.0 * k, 16.0 * k),
                            7.0 * k,
                            Color::rgba(1.0, 1.0, 1.0, alpha),
                        );
                    }
                    let base = if active { theme::ICON_SIZE } else { theme::ICON_SIZE_IDLE };
                    let size = base * k * scale;
                    let color = if active || hover > 0.2 { theme::TEXT } else { theme::TEXT_DIM };
                    // Lift the glyph a little so the running-page dot fits below it.
                    let glyph_rect = Rect::new(c.x - r.w / 2.0, c.y - r.h / 2.0 - 1.5 * k, r.w, r.h);
                    if emoji {
                        ctx.text(glyph, glyph_rect, TextStyle::emoji(size));
                    } else {
                        ctx.text(glyph, glyph_rect, TextStyle::icon(size, color));
                    }
                    if active {
                        ctx.fill_circle(
                            Point { x: c.x, y: c.y + 6.8 * k },
                            1.35 * k,
                            Color::rgba(1.0, 1.0, 1.0, if hover > 0.2 { 1.0 } else { 0.75 }),
                        );
                    }
                }

                // Current page, sliding in during page changes.
                ctx.opacity = alpha * (1.0 - page_shift.abs()).clamp(0.0, 1.0);
                let dx = page_shift * theme::PAGE_SLIDE;
                if picker {
                    draw_picker(
                        ctx,
                        body.offset(dx, 0.0),
                        &picker_tiles,
                        &picker_sizes,
                        shown_bg,
                        shown_size,
                        size_hover,
                        dx,
                    );
                } else if editing {
                    draw_editor(ctx, body.offset(dx, 0.0), &chips, chip_hover, dx);
                } else if controls_open {
                    controls.draw(ctx, body.offset(dx, 0.0), dx);
                } else if overview && cards.is_empty() {
                    let hint = "No cards yet. Click \u{270E} at the top right to add some.";
                    ctx.text(hint, body, TextStyle::new(12.0, Weight::Regular, theme::TEXT_DIM).align(Align::Center));
                } else if overview {
                    for &(i, r) in &cards {
                        let r = r.offset(dx, 0.0);
                        let accent = pages[i].card_accent().unwrap_or(theme::ACCENT);
                        draw_card_background(ctx, r, accent, card_hover == Some(i));
                        let content = card_content(r);
                        ctx.push_clip(r);
                        pages[i].draw_card(ctx, content);
                        if let (Some(c), Some(w)) = (calendar, weather) {
                            if c == i && !weather_has_card {
                                let band = Rect::new(content.right() - 72.0, content.y, 72.0, 22.0);
                                pages[w].draw_summary(ctx, band);
                            }
                        }
                        ctx.pop_clip();
                    }
                } else {
                    let area = body.offset(dx, 0.0);
                    ctx.push_clip(body);
                    pages[current].draw(ctx, area);
                    ctx.pop_clip();
                }
                ctx.pop_clip();
            }
        });
    }

    fn arrow_hit(&self, pt: Point) -> Option<isize> {
        if self.on_overview() {
            return None;
        }
        let p = self.expanded_panel();
        let cy = self.body().center().y;
        let hit = |cx: f32| (pt.x - cx).hypot(pt.y - cy) <= theme::ARROW_RADIUS + 6.0;
        if hit(p.x + theme::ARROW_INSET) {
            Some(-1)
        } else if hit(p.right() - theme::ARROW_INSET) {
            Some(1)
        } else {
            None
        }
    }

    fn icon_hit(&self, pt: Point) -> Option<usize> {
        self.icon_rects().iter().position(|r| r.inset(-1.0, -1.0).contains(pt))
    }

    fn page_mouse(&mut self, ev: Mouse) -> bool {
        if self.on_overview() {
            return self.overview_mouse(ev);
        }
        let area = self.body();
        let mut host = Host { hwnd: self.hwnd, want_keyboard: false };
        let redraw = self.pages[self.current].on_mouse(ev, area, &mut host);
        if host.want_keyboard && !self.keyboard {
            self.keyboard = true;
            unsafe {
                let _ = SetForegroundWindow(self.hwnd);
                let _ = SetFocus(self.hwnd);
            }
        } else if self.keyboard && !self.pages[self.current].editing() {
            // The page finished editing through a click (e.g. committed by clicking elsewhere).
            self.keyboard = false;
        }
        redraw
    }

    fn track_leave(&self) {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.hwnd,
            dwHoverTime: 0,
        };
        unsafe {
            let _ = TrackMouseEvent(&mut tme);
        }
    }

    fn cursor_inside(&self) -> bool {
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_err() || !ScreenToClient(self.hwnd, &mut pt).as_bool() {
                return false;
            }
        }
        self.panel().contains(Point { x: pt.x as f32 / self.scale, y: pt.y as f32 / self.scale })
    }

    fn on_mouse_move(&mut self, pt: Point) {
        if !self.hovering {
            self.hovering = true;
            self.track_leave();
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_COLLAPSE);
            }
        }
        self.set_page_hotkeys(true);
        // A peek keeps the collapsed size while it is on screen so it can be
        // clicked; hovering it opens the notch once the peek is gone.
        if !self.peek_visible() {
            self.set_expanded(true);
        }
        if self.is_expanded() && self.page_mouse(Mouse::Move(pt)) && !self.animating {
            self.redraw();
        } else if self.is_expanded()
            && self.icon_dock_rect().is_some_and(|d| d.inset(-2.0, -2.0).contains(pt))
            && !self.animating
        {
            // The dock magnifies icons continuously, so redraw while the cursor
            // is on it even when the page below reports no change.
            self.redraw();
        }
    }

    /// Windows also posts WM_MOUSELEAVE on clicks and window-region changes
    /// while the cursor is still inside, so collapsing waits briefly and then
    /// re-checks the real cursor position.
    fn on_mouse_leave(&mut self) {
        self.hovering = false;
        let redraw = self.page_mouse(Mouse::Leave);
        unsafe {
            SetTimer(self.hwnd, TIMER_COLLAPSE, 250, None);
        }
        if redraw && !self.animating {
            self.redraw();
        }
    }

    fn on_collapse_timer(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_COLLAPSE);
        }
        if self.cursor_inside() {
            self.hovering = true;
            self.track_leave();
            return;
        }
        self.set_page_hotkeys(false);
        if !self.keyboard && !self.dragging && !self.pinned && !self.pages[self.current].editing() {
            self.set_expanded(false);
        }
    }

    fn on_button(&mut self, pt: Point, down: bool, double: bool) {
        if !self.is_expanded() {
            return;
        }
        if down {
            if self.on_overview() && self.controls_button().contains(pt) {
                if self.controls.is_open() {
                    self.controls.close_panel();
                    self.controls_return = None;
                } else {
                    self.controls.open_panel();
                    self.card_editing = false;
                    self.picker_open = false;
                    self.background_preview = None;
                }
                self.update_targets();
                self.start_animation();
                if !self.animating {
                    self.redraw();
                }
                return;
            }
            if self.on_overview() && self.edit_button().contains(pt) {
                self.controls.close_panel();
                self.controls_return = None;
                self.card_editing = !self.card_editing;
                self.picker_open = false;
                self.chip_hover = None;
                if !self.animating {
                    self.redraw();
                }
                return;
            }
            if self.on_overview() && self.style_button().contains(pt) {
                self.controls.close_panel();
                self.controls_return = None;
                self.picker_open = !self.picker_open;
                self.card_editing = false;
                self.background_preview = None;
                self.size_hover = None;
                self.update_targets();
                self.start_animation();
                return;
            }
            if let Some(dir) = self.arrow_hit(pt) {
                let n = self.pages.len() as isize;
                let next = (self.current as isize + dir).rem_euclid(n) as usize;
                self.go_to(next);
                return;
            }
            if let Some(i) = self.icon_hit(pt) {
                self.go_to(i);
                return;
            }
        }
        let ev = match (down, double) {
            (true, true) => Mouse::DoubleClick(pt),
            (true, false) => Mouse::Down(pt),
            (false, _) => Mouse::Up(pt),
        };
        if self.page_mouse(ev) && !self.animating {
            self.redraw();
        }
    }

    fn on_drag_enter(&mut self) {
        self.dragging = true;
        if let Some(i) = self.pages.iter().position(|p| p.accepts_files()) {
            self.go_to(i);
        }
        self.set_expanded(true);
    }

    fn on_drag_leave(&mut self) {
        self.dragging = false;
        unsafe {
            SetTimer(self.hwnd, TIMER_COLLAPSE, 250, None);
        }
    }

    fn on_drop_data(&mut self, data: DropData) {
        self.dragging = false;
        match data {
            DropData::Files(paths) => self.on_drop(paths),
            DropData::Url { url, title } => {
                // Links become .url shortcuts in the local data folder, then go on the shelf.
                let dir = store::local_dir().join("Links");
                let _ = std::fs::create_dir_all(&dir);
                if let Ok(path) = droptarget::save_url_shortcut(&dir, &url, title.as_deref()) {
                    self.on_drop(vec![path]);
                }
            }
        }
    }

    fn on_drop(&mut self, paths: Vec<PathBuf>) {
        if let Some(i) = self.pages.iter().position(|p| p.accepts_files()) {
            self.go_to(i);
            self.pages[i].on_drop_files(&paths);
            self.set_expanded(true);
            self.redraw();
        }
    }

    fn on_tick(&mut self) {
        self.guard_z_order();
        if self.updates_enabled {
            self.update_countdown = self.update_countdown.saturating_sub(1);
            if self.update_countdown == 0 {
                update::check_now();
                self.update_countdown = 6 * 60 * 60;
            }
        }
        if let Some(clock) = &mut self.desktop_clock {
            clock.tick();
        }
        let st = unsafe { GetLocalTime() };
        let mut redraw = st.wMinute != self.minute;
        self.minute = st.wMinute;
        self.refresh_battery();
        for page in &mut self.pages {
            redraw |= page.tick();
        }
        if self.on_overview() && self.controls.is_open() {
            redraw |= self.controls.tick();
        }
        self.refresh_activity();
        if redraw && !self.animating {
            self.redraw();
        }
    }

    fn on_wake(&mut self) {
        let mut redraw = false;
        for page in &mut self.pages {
            redraw |= page.poll();
        }
        if self.on_overview() && self.controls.is_open() {
            self.controls.tick();
            redraw = true;
        }
        self.refresh_activity();
        if redraw && !self.animating {
            self.redraw();
        }
    }

    fn end_keyboard(&mut self) {
        if !self.keyboard {
            return;
        }
        self.keyboard = false;
        self.pages[self.current].on_focus_lost();
        if !self.hovering && !self.pinned {
            self.set_expanded(false);
        }
        if !self.animating {
            self.redraw();
        }
    }

    fn on_char(&mut self, ch: char) {
        // Route text whenever a page is editing, not only when the `keyboard`
        // flag is set: `editing()` is the page's source of truth, and the flag
        // can be cleared spuriously (e.g. a `WM_KILLFOCUS` race on click).
        if !(self.keyboard || self.pages[self.current].editing()) {
            return;
        }
        if self.pages[self.current].on_char(ch) && !self.animating {
            self.redraw();
        }
    }

    fn on_key(&mut self, vk: u16) {
        if !(self.keyboard || self.pages[self.current].editing()) {
            return;
        }
        let redraw = self.pages[self.current].on_key(vk);
        if !self.pages[self.current].editing() {
            self.end_keyboard();
        } else if redraw && !self.animating {
            self.redraw();
        }
    }

    /// Collapsed, nothing else on screen, mascot enabled and battery not low.
    fn mascot_eligible(&self) -> bool {
        let battery_ok = self.battery.plugged || self.battery.percent.map_or(true, |p| p > 20);
        self.mascot_enabled
            && self.expand.target < 0.5
            && self.expand.value < 0.05
            && !self.keyboard
            && battery_ok
            && self.charge.is_none()
            && self.charge_t.value < 0.05
            && self.activity.is_none()
            && self.peek.is_none()
    }

    /// Advances the mascot to now; returns true while it needs animation frames.
    fn step_mascot(&mut self) -> bool {
        let now = Instant::now();
        let dt = (now - self.mascot_last).as_secs_f32();
        self.mascot_last = now;
        let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        let idle_ms = unsafe {
            if GetLastInputInfo(&mut info).as_bool() {
                GetTickCount().wrapping_sub(info.dwTime)
            } else {
                0
            }
        };
        let mut cursor = Point::default();
        let mut pt = POINT::default();
        unsafe {
            if GetCursorPos(&mut pt).is_ok() && ScreenToClient(self.hwnd, &mut pt).as_bool() {
                let c = self.panel().center();
                cursor = Point { x: pt.x as f32 / self.scale - c.x, y: pt.y as f32 / self.scale - c.y };
            }
        }
        let eligible = self.mascot_eligible();
        self.mascot.update(dt, idle_ms, eligible, cursor)
    }

    /// Polls idle time twice a second while no animation is running, so the
    /// mascot can appear after 15 s of inactivity.
    fn on_mascot_timer(&mut self) {
        if !self.animating && self.step_mascot() {
            self.start_animation();
        }
    }

    fn show_tray_menu(&mut self) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let available = if self.updates_enabled { update::available() } else { None };
            if let Some(update) = &available {
                let label = HSTRING::from(format!("Download Ada {}", update.version));
                let _ = AppendMenuW(menu, MF_STRING, MENU_UPDATE, &label);
                let _ = SetMenuDefaultItem(menu, MENU_UPDATE as u32, 0);
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }
            let startup_flags = if startup_enabled() { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, startup_flags, MENU_STARTUP, w!("Start with Windows"));
            let mascot_flags = if self.mascot_enabled { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, mascot_flags, MENU_MASCOT, w!("Ada Mascot"));
            let minimal_flags = if self.minimal { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, minimal_flags, MENU_MINIMAL, w!("Minimal notch"));
            let monitors = monitors();
            if !monitors.is_empty() {
                if let Ok(submenu) = CreatePopupMenu() {
                    let selected = selected_monitor(&monitors, self.monitor.as_deref());
                    for (i, monitor) in monitors.iter().enumerate() {
                        let rect = monitor.rect;
                        let primary = if monitor.primary { " (primary)" } else { "" };
                        let label = HSTRING::from(format!(
                            "{}: {}x{}{primary}",
                            i + 1,
                            rect.right - rect.left,
                            rect.bottom - rect.top
                        ));
                        let flags = if selected.is_some_and(|m| m.handle == monitor.handle) {
                            MF_STRING | MF_CHECKED
                        } else {
                            MF_STRING
                        };
                        let _ = AppendMenuW(submenu, flags, MENU_MONITOR_FIRST + i, &label);
                    }
                    if AppendMenuW(menu, MF_POPUP, submenu.0 as usize, w!("Notch monitor")).is_err() {
                        let _ = DestroyMenu(submenu);
                    }
                }
            }
            if let Ok(submenu) = CreatePopupMenu() {
                for (i, (_, label, _)) in BACKGROUNDS.iter().enumerate() {
                    let flags = if i == self.background && self.background_chosen { MF_STRING | MF_CHECKED } else { MF_STRING };
                    let _ = AppendMenuW(submenu, flags, MENU_BG_FIRST + i, &HSTRING::from(*label));
                }
                if AppendMenuW(menu, MF_POPUP, submenu.0 as usize, w!("Background")).is_err() {
                    let _ = DestroyMenu(submenu);
                }
            }
            if let Ok(submenu) = CreatePopupMenu() {
                for (i, (_, label)) in SIZE_OPTIONS.iter().enumerate() {
                    let flags = if i == self.size { MF_STRING | MF_CHECKED } else { MF_STRING };
                    let _ = AppendMenuW(submenu, flags, MENU_SIZE_FIRST + i, &HSTRING::from(*label));
                }
                if AppendMenuW(menu, MF_POPUP, submenu.0 as usize, w!("Notch size")).is_err() {
                    let _ = DestroyMenu(submenu);
                }
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings…"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit"));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, self.hwnd, None);
            let _ = DestroyMenu(menu);
            match cmd.0 as usize {
                MENU_UPDATE => {
                    if let Some(update) = available {
                        let _ = ShellExecuteW(None, w!("open"), &HSTRING::from(update.url), None, None, SW_SHOWNORMAL);
                    }
                }
                MENU_STARTUP => set_startup(!startup_enabled()),
                MENU_MASCOT => {
                    let value = if self.mascot_enabled { "0" } else { "1" };
                    self.set_setting("mascot", value);
                    self.on_mascot_timer();
                }
                MENU_MINIMAL => {
                    let value = if self.minimal { "0" } else { "1" };
                    self.set_setting("minimal", value);
                }
                MENU_SETTINGS => {
                    let _ = crate::settings_window::open();
                }
                MENU_EXIT => {
                    let _ = DestroyWindow(self.hwnd);
                }
                id if (MENU_BG_FIRST..MENU_BG_FIRST + BACKGROUNDS.len()).contains(&id) => {
                    self.set_setting(BG_KEY, BACKGROUNDS[id - MENU_BG_FIRST].0);
                }
                id if (MENU_SIZE_FIRST..MENU_SIZE_FIRST + SIZE_OPTIONS.len()).contains(&id) => {
                    self.set_setting(SIZE_KEY, SIZE_OPTIONS[id - MENU_SIZE_FIRST].0);
                }
                id if id >= MENU_MONITOR_FIRST => {
                    if let Some(monitor) = monitors.get(id - MENU_MONITOR_FIRST) {
                        self.set_setting("monitor", &monitor.device);
                    }
                }
                _ => {}
            }
        }
    }
}

/// (bottom corner radius, top ear radius) for an expansion `t` (may overshoot 0..1).
fn corner_radii(t: f32) -> (f32, f32) {
    let t = t.max(0.0);
    (
        theme::BOTTOM_RADIUS_BASE + theme::BOTTOM_RADIUS_GROWTH * t,
        theme::EAR_RADIUS_BASE + theme::EAR_RADIUS_GROWTH * t,
    )
}

/// Routes OLE drag-and-drop callbacks (UI thread) to the shell. They arrive
/// from the message loop, outside any App borrow, except when our own shelf
/// starts a drag; those nested calls are ignored.
struct ShellDrop;

fn with_app(f: impl FnOnce(&mut App)) {
    APP.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            if let Some(app) = slot.as_mut() {
                f(app);
            }
        }
    });
}

impl DropHandler for ShellDrop {
    fn drag_enter(&self) {
        with_app(App::on_drag_enter);
    }

    fn drag_leave(&self) {
        with_app(App::on_drag_leave);
    }

    fn drop(&self, data: DropData) {
        with_app(|app| app.on_drop_data(data));
    }
}

/// Page icon for the navigation row at the bottom of the expanded panel:
/// `(glyph, emoji)` keyed by the page id stored in settings. Icons are Segoe
/// MDL2 / Fluent code points; the football page keeps the emoji ball its card
/// already uses, since the icon fonts have no ball glyph.
fn page_icon(id: &str) -> (&'static str, bool) {
    match id {
        "overview" => ("\u{E8A9}", false),      // tiles
        "media" => ("\u{E8D6}", false),         // music note
        "shelf" => ("\u{E8B9}", false),         // folder
        "todo" => ("\u{E73A}", false),          // check box
        "clipboard" => ("\u{E77F}", false),     // paste
        "calendar" => ("\u{E787}", false),      // calendar
        "focus" => ("\u{E916}", false),         // stopwatch
        "reminders" => ("\u{EA8F}", false),     // bell
        "weather" => ("\u{E753}", false),       // cloud
        "football" => ("\u{26BD}", true),       // soccer ball
        "system" => ("\u{E7C0}", false),        // server rack
        "claude" => ("\u{E99A}", false),        // robot
        "opencode" => ("\u{E943}", false),      // code
        "notifications" => ("\u{E7E7}", false), // message bubble
        "privacy" => ("\u{E722}", false),       // camera
        "games" => ("\u{E7FC}", false),         // game controller
        "settings" => ("\u{E713}", false),      // gear
        _ => ("\u{E71D}", false),               // bulleted list
    }
}

/// Peek layout: accent icon bubble on the left, title and body on the right.
fn draw_peek(ctx: &mut DrawCtx, panel: Rect, p: &Peek) {
    let c = Point { x: panel.x + 34.0, y: panel.h / 2.0 + 2.0 };
    ctx.fill_circle(c, 17.0, p.accent.with_alpha(0.22));
    let icon = Rect::new(c.x - 14.0, c.y - 14.0, 28.0, 28.0);
    if p.emoji {
        ctx.text(&p.icon, icon, TextStyle::emoji(17.0));
    } else {
        ctx.text(&p.icon, icon, TextStyle::icon(15.0, p.accent));
    }
    let x = panel.x + 62.0;
    let w = (panel.right() - 18.0 - x).max(0.0);
    let mid = panel.h / 2.0 + 2.0;
    ctx.text(&p.title, Rect::new(x, mid - 18.0, w, 18.0), TextStyle::new(13.5, Weight::Bold, theme::TEXT));
    ctx.text(&p.body, Rect::new(x, mid, w, 18.0), TextStyle::new(12.0, Weight::Regular, theme::TEXT_DIM));
}

/// Look picker shown on the Overview until a style is chosen (and again from
/// the palette button): a heading, one tile per background style (each
/// previewing its panel opacity over a colorful backdrop) and the notch size
/// options below them.
fn draw_picker(
    ctx: &mut DrawCtx,
    body: Rect,
    tiles: &[(usize, Rect)],
    sizes: &[(usize, Rect)],
    shown_bg: usize,
    shown_size: usize,
    size_hover: Option<usize>,
    dx: f32,
) {
    let top = body.y + ((body.h - PICKER_GROUP_H) / 2.0).max(0.0);
    let heading = Rect::new(body.x, top, body.w, 18.0);
    ctx.text(
        "Pick a look for your notch",
        heading,
        TextStyle::new(13.5, Weight::Bold, theme::TEXT).align(Align::Center),
    );
    let hint = Rect::new(body.x, top + 17.0, body.w, 14.0);
    ctx.text(
        "Hover to preview, click to choose. You can change it later in Settings.",
        hint,
        TextStyle::new(10.5, Weight::Regular, theme::TEXT_DIM).align(Align::Center),
    );
    let label = |ctx: &mut DrawCtx, y: f32, text: &str| {
        ctx.text(
            text,
            Rect::new(body.x, y, body.w, PICKER_LABEL_H),
            TextStyle::new(10.5, Weight::Semibold, theme::TEXT_FAINT).align(Align::Center),
        );
    };
    label(ctx, top + PICKER_BG_LABEL_Y, "Background");
    for &(i, r) in tiles {
        let r = r.offset(dx, 0.0);
        // Backdrop standing in for the wallpaper.
        ctx.fill_rect_gradient(
            r,
            12.0,
            Point { x: r.x, y: r.y },
            Point { x: r.right(), y: r.bottom() },
            &[(0.0, Color::rgba(0.93, 0.30, 0.62, 1.0)), (0.5, Color::rgba(0.55, 0.38, 1.0, 1.0)), (1.0, Color::rgba(0.10, 0.85, 0.65, 1.0))],
        );
        // The panel at this style's opacity.
        ctx.fill_rect(r.inset(7.0, 7.0), 8.0, theme::BG.with_alpha(BACKGROUNDS[i].2));
        ctx.text(BACKGROUNDS[i].1, r.inset(7.0, 7.0), TextStyle::new(12.0, Weight::Bold, theme::TEXT).align(Align::Center));
        let (color, width) = if i == shown_bg { (theme::TEXT, 2.0) } else { (theme::BORDER, 1.0) };
        ctx.stroke_rect(r, 12.0, color, width, false);
    }
    label(ctx, top + PICKER_SIZE_LABEL_Y, "Size");
    for &(i, r) in sizes {
        let r = r.offset(dx, 0.0);
        let active = i == shown_size;
        let hovered = size_hover == Some(i);
        let fill = if active {
            theme::TEXT
        } else if hovered {
            theme::CARD_HOVER
        } else {
            theme::CARD
        };
        ctx.fill_rect(r, r.h / 2.0, fill);
        if !active {
            ctx.stroke_rect(r, r.h / 2.0, theme::BORDER.with_alpha(0.5), 1.0, false);
        }
        let fg = if active { theme::BG } else { theme::TEXT };
        // A tiny notch bar whose width previews the size.
        let bar_w = [22.0, 30.0, 38.0].get(i).copied().unwrap_or(30.0);
        let bar = Rect::new(r.center().x - bar_w / 2.0, r.y + 6.0, bar_w, 5.0);
        ctx.fill_rect(bar, 2.5, fg.with_alpha(if active { 0.85 } else { 0.45 }));
        ctx.text(
            SIZE_OPTIONS.get(i).map_or("", |(_, name)| *name),
            Rect::new(r.x, r.y + 12.0, r.w, r.h - 14.0),
            TextStyle::new(11.0, Weight::Semibold, fg).align(Align::Center),
        );
    }
}

/// One page in the card editor.
struct Chip {
    page: usize,
    rect: Rect,
    title: String,
    accent: Color,
    /// Position among the shown cards (0 = first), `None` = not shown.
    position: Option<usize>,
}

/// Card editor: a hint line and one chip per page; shown cards are filled with
/// their accent and numbered, and offer a "move left" arrow on hover.
fn draw_editor(ctx: &mut DrawCtx, body: Rect, chips: &[Chip], hover: Option<(usize, bool)>, dx: f32) {
    let hint = format!("Pick up to {MAX_CARDS} cards. Click to add or remove, \u{2190} moves a card left.");
    let head = Rect::new(body.x, body.y, body.w, 16.0);
    ctx.text(&hint, head, TextStyle::new(11.0, Weight::Regular, theme::TEXT_DIM).align(Align::Center));
    for chip in chips {
        let r = chip.rect.offset(dx, 0.0);
        let hovered = hover.map(|(p, _)| p) == Some(chip.page);
        match chip.position {
            Some(_) => {
                ctx.fill_rect(r, CHIP_H / 2.0, chip.accent.with_alpha(if hovered { 0.95 } else { 0.78 }));
            }
            None => {
                ctx.fill_rect(r, CHIP_H / 2.0, if hovered { theme::CARD_HOVER } else { theme::CARD });
                ctx.stroke_rect(r, CHIP_H / 2.0, chip.accent.with_alpha(0.6), 1.0, false);
            }
        }
        let mut text_x = r.x + 10.0;
        if let Some(pos) = chip.position {
            let c = Point { x: r.x + 13.0, y: r.center().y };
            ctx.fill_circle(c, 8.0, Color::rgba(0.0, 0.0, 0.0, 0.35));
            let n = Rect::new(c.x - 8.0, c.y - 8.0, 16.0, 16.0);
            ctx.text(&(pos + 1).to_string(), n, TextStyle::new(10.5, Weight::Bold, theme::TEXT).align(Align::Center));
            text_x = r.x + 25.0;
        }
        let movable = chip.position.is_some_and(|p| p > 0) && hovered;
        let text_right = if movable { r.right() - CHIP_MOVE_W } else { r.right() - 8.0 };
        let label = Rect::new(text_x, r.y, (text_right - text_x).max(0.0), r.h);
        ctx.push_clip(label);
        ctx.text(&chip.title, label, TextStyle::new(11.5, Weight::Medium, theme::TEXT));
        ctx.pop_clip();
        if movable {
            let on_arrow = hover == Some((chip.page, true));
            let a = Rect::new(r.right() - CHIP_MOVE_W, r.y, CHIP_MOVE_W - 4.0, r.h);
            if on_arrow {
                ctx.fill_rect(a.inset(1.0, 4.0), 8.0, Color::rgba(0.0, 0.0, 0.0, 0.3));
            }
            ctx.text("\u{E72B}", a, TextStyle::icon(10.0, theme::TEXT));
        }
    }
}

/// Content area of an Overview card (what `Page::draw_card` receives).
fn card_content(card: Rect) -> Rect {
    card.inset(CARD_PAD_X, CARD_PAD_Y)
}

/// Overview card background: a translucent diagonal gradient of the page's
/// accent (no dark base, so the color stays bright), a soft top highlight and
/// a thin accent border.
fn draw_card_background(ctx: &mut DrawCtx, r: Rect, accent: Color, hovered: bool) {
    let boost = if hovered { 0.10 } else { 0.0 };
    ctx.fill_rect_gradient(
        r,
        theme::CARD_RADIUS,
        Point { x: r.x, y: r.y },
        Point { x: r.right(), y: r.bottom() },
        &[(0.0, accent.with_alpha(0.78 + boost)), (0.6, accent.with_alpha(0.52 + boost)), (1.0, accent.with_alpha(0.38 + boost))],
    );
    ctx.fill_rect_gradient(
        r,
        theme::CARD_RADIUS,
        Point { x: r.x, y: r.y },
        Point { x: r.x, y: r.y + r.h * 0.5 },
        &[(0.0, Color::rgba(1.0, 1.0, 1.0, 0.10)), (1.0, Color::rgba(1.0, 1.0, 1.0, 0.0))],
    );
    ctx.stroke_rect(r, theme::CARD_RADIUS, accent.with_alpha(if hovered { 0.75 } else { 0.40 }), 1.0, false);
}

/// Total width of the battery glyph (body + gap + nub) at scale 1.
const BATTERY_GLYPH_W: f32 = 22.0 + 1.6 + 2.2;

/// Apple-style battery glyph centered on `center`: a rounded body with a
/// terminal nub, a fill that follows `fill` (0..1), and a white bolt while
/// charging. Returns the inner fill area for effects that want to sit on it.
fn draw_battery(
    ctx: &mut DrawCtx,
    center: Point,
    battery: &Battery,
    fill: f32,
    scale: f32,
    bolt_pop: f32,
) -> Rect {
    let w = 22.0 * scale;
    let h = 11.0 * scale;
    let gap = 1.6 * scale;
    let nub_w = 2.2 * scale;
    let body = Rect::new(center.x - BATTERY_GLYPH_W * scale / 2.0, center.y - h / 2.0, w, h);
    let radius = 3.1 * scale;
    let stroke = (1.15 * scale).max(1.0);
    let outline = Color::rgba(1.0, 1.0, 1.0, 0.55);
    let color = battery_color(battery);

    if battery.plugged {
        let glow = theme::CHARGE_GREEN;
        ctx.glow_ellipse(center, 17.0 * scale, 11.0 * scale, glow.with_alpha(0.22), glow.with_alpha(0.0));
    }
    ctx.fill_rect(body, radius, Color::rgba(1.0, 1.0, 1.0, 0.06));

    let inner = body.inset(stroke * 1.8, stroke * 1.8);
    let level = fill.clamp(0.0, 1.0);
    if level > 0.0 {
        let fw = (inner.w * level).clamp((1.5 * scale).min(inner.w), inner.w);
        ctx.fill_rect(Rect::new(inner.x, inner.y, fw, inner.h), (inner.h * 0.32).max(1.0), color);
    }
    // Outline last so the fill never covers it.
    ctx.stroke_rect(body, radius, outline, stroke, false);

    let nub = Rect::new(body.right() + gap, center.y - h * 0.24, nub_w, h * 0.48);
    ctx.fill_rect(nub, nub_w / 2.0, outline);

    if battery.plugged && bolt_pop > 0.01 {
        draw_bolt(ctx, center, h * 0.80, bolt_pop, Color::rgba(1.0, 1.0, 1.0, 0.97));
    }
    inner
}

/// Lightning bolt centered on `center`; `pop` (0..1) scales it in.
fn draw_bolt(ctx: &mut DrawCtx, center: Point, height: f32, pop: f32, color: Color) {
    let h = height * pop.clamp(0.0, 1.2);
    if h <= 0.2 {
        return;
    }
    let w = h * 0.52;
    let (x, y) = (center.x - w / 2.0, center.y - h / 2.0);
    let at = |px: f32, py: f32| Point { x: x + px * w, y: y + py * h };
    ctx.fill_polygon(
        &[at(0.64, 0.0), at(0.02, 0.56), at(0.40, 0.56), at(0.22, 1.0), at(0.90, 0.40), at(0.50, 0.40)],
        color,
    );
}

/// The charger plug-in celebration: a green glow, expanding rings, sparks and
/// a large battery filling up, with "Charging" text. `fade` crossfades it with
/// the idle content when the notch settles back.
fn draw_charge(ctx: &mut DrawCtx, panel: Rect, burst: &ChargeBurst, fade: f32) {
    let elapsed = burst.started.elapsed().as_secs_f32();
    let cy = panel.h / 2.0;

    let title = if burst.percent >= 100 { "Fully charged" } else { "Charging" };
    let subtitle = format!("{}% battery", burst.percent);
    let title_style = TextStyle::new(14.0, Weight::Bold, theme::TEXT);
    let sub_style = TextStyle::new(11.5, Weight::Medium, theme::CHARGE_GREEN);
    // Lay the hero battery and the text out as one centered group.
    let hero_w = BATTERY_GLYPH_W * 2.2;
    let text_w = ctx.measure_text(title, &title_style).max(ctx.measure_text(&subtitle, &sub_style));
    let start = panel.x + (panel.w - (hero_w + 14.0 + text_w)).max(0.0) / 2.0;
    let bx = start + hero_w / 2.0;

    // Fade in as the notch grows; `fade` takes it out while the notch shrinks.
    let alpha = smoothstep((elapsed / 0.22).clamp(0.0, 1.0)) * fade;
    if alpha <= 0.005 {
        return;
    }
    ctx.opacity = alpha;

    let pulse = 1.0 + 0.05 * (elapsed * 7.0).sin() * (-elapsed * 0.9).exp();
    let glow = theme::CHARGE_GREEN;
    ctx.glow_ellipse(
        Point { x: bx, y: cy },
        58.0 * pulse,
        32.0 * pulse,
        glow.with_alpha(0.30),
        glow.with_alpha(0.0),
    );

    // Two rings ripple out from the battery.
    for delay in [0.02, 0.24] {
        let t = ((elapsed - delay) / 0.85).clamp(0.0, 1.0);
        if t > 0.0 && t < 1.0 {
            let e = ease_out(t);
            let w = 52.0 + 40.0 * e;
            let h = 26.0 + 22.0 * e;
            let a = (1.0 - t) * 0.55;
            ctx.stroke_rect(Rect::new(bx - w / 2.0, cy - h / 2.0, w, h), h / 2.0, glow.with_alpha(a), 1.6, false);
        }
    }

    // Sparks fly outward and fade.
    for i in 0..12 {
        let t = ((elapsed - 0.10 - i as f32 * 0.035) / 0.75).clamp(0.0, 1.0);
        if t <= 0.0 || t >= 1.0 {
            continue;
        }
        let angle = i as f32 / 12.0 * TAU + 0.35;
        let dist = 20.0 + ease_out(t) * (30.0 + (i % 4) as f32 * 6.0);
        let p = Point { x: bx + angle.cos() * dist, y: cy + angle.sin() * dist * 0.55 };
        let a = (1.0 - t) * 0.9;
        let r = (1.1 + (i % 3) as f32 * 0.45) * (1.0 - t * 0.5);
        if i % 3 == 0 {
            // A few four-point stars among the round sparks.
            let star = [
                Point { x: p.x, y: p.y - r * 2.2 },
                Point { x: p.x + r * 0.9, y: p.y },
                Point { x: p.x, y: p.y + r * 2.2 },
                Point { x: p.x - r * 0.9, y: p.y },
            ];
            ctx.fill_polygon(&star, theme::TEXT.with_alpha(a));
        } else {
            ctx.fill_circle(p, r, glow.with_alpha(a));
        }
    }

    // The hero battery pops in, then fills up.
    let pop = ease_out_back((elapsed / 0.38).clamp(0.0, 1.0));
    let scale = 0.55 + 0.45 * pop;
    let fill_t = ((elapsed - 0.10) / 0.80).clamp(0.0, 1.0);
    let fill = burst.from + (burst.to - burst.from) * ease_out(fill_t);
    let bolt = ease_out_back(((elapsed - 0.22) / 0.40).clamp(0.0, 1.0));
    let hero = Battery { percent: Some(burst.percent), plugged: true };
    ctx.set_transform(scale, Point { x: bx, y: cy }, Point::default());
    let inner = draw_battery(ctx, Point { x: bx, y: cy }, &hero, fill, 2.2, bolt);
    // Bright leading edge while the green wave sweeps across the fill.
    if fill_t > 0.02 && fill_t < 0.98 {
        let edge = inner.x + inner.w * fill.clamp(0.0, 1.0);
        ctx.fill_rect(Rect::new(edge - 1.1, inner.y, 2.2, inner.h), 1.1, Color::rgba(1.0, 1.0, 1.0, 0.65));
    }
    ctx.reset_transform();

    // Text slides in from the right.
    let text_in = smoothstep(((elapsed - 0.16) / 0.30).clamp(0.0, 1.0));
    let tx = start + hero_w + 14.0 + (1.0 - text_in) * 6.0;
    let right = (panel.right() - 16.0 - tx).max(0.0);
    ctx.opacity = alpha * text_in;
    ctx.text(title, Rect::new(tx, cy - 18.0, right, 19.0), title_style);
    ctx.text(&subtitle, Rect::new(tx, cy + 1.0, right, 17.0), sub_style);
    ctx.opacity = alpha;
}

fn startup_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

fn set_startup(enable: bool) {
    unsafe {
        // Legacy name.
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("YESDEV"));
        if enable {
            let Ok(exe) = std::env::current_exe() else { return };
            let value: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain(Some(0)).collect();
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                (value.len() * 2) as u32,
            );
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
        }
    }
}

/// The Ada icon at the system's small-icon size, built from embedded PNGs so it
/// also works in debug builds (release builds additionally embed `ada.ico`).
fn app_icon() -> (HICON, bool) {
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON);
        let png: &[u8] = if size <= 16 {
            include_bytes!("../assets/icon/ada_16.png")
        } else {
            include_bytes!("../assets/icon/ada_32.png")
        };
        match CreateIconFromResourceEx(png, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR) {
            Ok(icon) => (icon, true),
            Err(_) => (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false),
        }
    }
}

fn add_tray_icon(hwnd: HWND) {
    unsafe {
        let (icon, owned) = app_icon();
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: icon,
            ..Default::default()
        };
        for (dst, src) in nid.szTip.iter_mut().zip("Ada".encode_utf16()) {
            *dst = src;
        }
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        if owned {
            let _ = DestroyIcon(icon);
        }
    }
}

fn remove_tray_icon(hwnd: HWND) {
    unsafe {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn dropped_paths(drop: HDROP) -> Vec<PathBuf> {
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(drop, i, Some(&mut buf));
            paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
        DragFinish(drop);
        paths
    }
}

/// Watches the mouse wheel globally, so a horizontal swipe is seen even when
/// the notch is not the active window (`WM_MOUSEHWHEEL` is sent to the active
/// window, and the notch never takes focus).
fn register_raw_input(hwnd: HWND) {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: 0x01, // generic desktop
        usUsage: 0x02,     // mouse; a touchpad pan is reported as one
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    }];
    unsafe {
        let _ = RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
    }
}

/// Development aid: `ADA_DEBUG_INPUT=1` appends every swipe delta to
/// `input.log` in the local data folder, to see what a touchpad really sends.
fn debug_input(kind: &str, delta: f32) {
    if std::env::var_os("ADA_DEBUG_INPUT").is_none() {
        return;
    }
    let path = store::local_dir().join("input.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 32 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let line = format!("{kind}\t{delta}\n");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = file.write_all(line.as_bytes());
    }
}

fn point_from_lparam(lparam: LPARAM, scale: f32) -> Point {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    Point { x: x / scale, y: y / scale }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if matches!(msg, m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed)) {
        add_tray_icon(hwnd);
        return LRESULT(0);
    }
    let handled = APP.with(|cell| {
        // Win32 re-enters the window procedure from calls like SetWindowRgn and
        // TrackPopupMenu; nested messages fall through to DefWindowProcW.
        let Ok(mut slot) = cell.try_borrow_mut() else {
            if matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED) {
                PLACEMENT_PENDING.set(true);
            }
            return None;
        };
        let app = slot.as_mut()?;
        match msg {
            WM_MOUSEMOVE => app.on_mouse_move(point_from_lparam(lparam, app.scale)),
            WM_MOUSELEAVE => app.on_mouse_leave(),
            WM_LBUTTONDOWN => {
                let pt = point_from_lparam(lparam, app.scale);
                if !app.on_peek_click(pt) {
                    app.on_button(pt, true, false);
                }
            }
            WM_LBUTTONDBLCLK => app.on_button(point_from_lparam(lparam, app.scale), true, true),
            WM_LBUTTONUP => app.on_button(point_from_lparam(lparam, app.scale), false, false),
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32 / WHEEL_DELTA as f32;
                let mut pt = POINT { x: (lparam.0 & 0xFFFF) as i16 as i32, y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32 };
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                let pt = Point { x: pt.x as f32 / app.scale, y: pt.y as f32 / app.scale };
                // Downward swipe/scroll on a page without its own scrolling
                // opens Controls; pages with lists keep the wheel.
                let opened = app.is_expanded()
                    && app.wheel_opens_controls()
                    && app.panel().contains(pt)
                    && app.on_wheel_gesture(delta);
                if opened {
                    return Some(LRESULT(0));
                }
                if app.is_expanded() && app.page_mouse(Mouse::Wheel(pt, delta)) && !app.animating {
                    app.redraw();
                }
            }
            WM_MOUSEHWHEEL => {
                // Two-finger swipe on a precision touchpad, when this window is
                // the one Windows picks.
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32 / WHEEL_DELTA as f32;
                debug_input("hwheel", delta);
                app.on_swipe(delta)
            }
            WM_INPUT => app.on_raw_input(lparam),
            WM_CHAR => {
                if let Some(ch) = char::from_u32(wparam.0 as u32) {
                    app.on_char(ch);
                }
            }
            WM_KEYDOWN => app.on_key(wparam.0 as u16),
            WM_KILLFOCUS => app.end_keyboard(),
            WM_DROPFILES => app.on_drop(dropped_paths(HDROP(wparam.0 as _))),
            WM_DISPLAYCHANGE | WM_DPICHANGED => app.place_window(),
            WM_POWERBROADCAST_MSG => app.refresh_battery(),
            WM_TIMER if wparam.0 == TIMER_ANIM => app.step_animation(),
            WM_TIMER if wparam.0 == TIMER_TICK => app.on_tick(),
            WM_TIMER if wparam.0 == TIMER_COLLAPSE => app.on_collapse_timer(),
            WM_TIMER if wparam.0 == TIMER_MASCOT => app.on_mascot_timer(),
            WM_TIMER if wparam.0 == TIMER_PEEK => app.on_peek_timer(),
            WM_HOTKEY => app.on_hotkey(wparam.0 as i32),
            WM_APP_CMD => app.on_commands(),
            WM_APP_WAKE => app.on_wake(),
            WM_APP_TRAY => {
                let event = (lparam.0 & 0xFFFF) as u32;
                if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                    app.show_tray_menu();
                } else if event == WM_LBUTTONUP {
                    app.set_expanded(app.expand.target < 0.5);
                }
            }
            WM_DESTROY => {
                unsafe {
                    let _ = RevokeDragDrop(hwnd);
                }
                remove_tray_icon(hwnd);
                unsafe { PostQuitMessage(0) };
            }
            _ => return None,
        }
        Some(LRESULT(0))
    });
    if handled.is_some() && PLACEMENT_PENDING.replace(false) {
        with_app(App::place_window);
    }
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

/// Development aid: `ADA_OFFSET_X` shifts the notch horizontally (e.g. to run next to another instance).
fn dev_offset_x() -> i32 {
    std::env::var("ADA_OFFSET_X").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// Composition window size for a DPI scale and notch-size scale. The window
/// only ever covers the widest panel plus room for the ears and the spring
/// overshoot; it is transparent and clipped to the panel otherwise.
fn window_size(scale: f32, size: f32) -> (i32, i32) {
    ((theme::WINDOW_W * size * scale).round() as i32, (theme::WINDOW_H * size * scale).round() as i32)
}

pub fn run() -> Result<()> {
    unsafe {
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        let instance = GetModuleHandleW(None)?;
        let class = w!("AdaNotch");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let scale = GetDpiForSystem() as f32 / 96.0;
        let (px_w, px_h) = window_size(scale, 1.0);
        let screen_w = GetSystemMetrics(SM_CXSCREEN);

        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_ACCEPTFILES,
            class,
            w!("Ada"),
            WS_POPUP,
            (screen_w - px_w) / 2 + dev_offset_x(),
            0,
            px_w,
            px_h,
            None,
            None,
            instance,
            None,
        )?;

        let (gfx_hwnd, gfx) = create_gfx(hwnd, px_w, px_h, scale)?;
        let _ = ShowWindow(gfx_hwnd, SW_SHOWNOACTIVATE);
        register_raw_input(hwnd);
        let waker = Waker::new(hwnd);
        let battery = read_battery();
        let mut app = App {
            hwnd,
            gfx_hwnd,
            gfx,
            scale,
            monitor: None,
            expand: Spring::new(0.0, theme::SIZE_STIFFNESS, theme::SIZE_DAMPING),
            width: Spring::new(theme::COLLAPSED_W, theme::SIZE_STIFFNESS, theme::SIZE_DAMPING),
            height: Spring::new(theme::COLLAPSED_H, theme::SIZE_STIFFNESS, theme::SIZE_DAMPING),
            peek_t: Spring::new(0.0, 300.0, 30.0),
            page_shift: Spring::new(0.0, 420.0, 40.0),
            last_frame: Instant::now(),
            animating: false,
            anim_interval: 0,
            last_region: (0, 0, 0),
            hidden_for_fullscreen: false,
            hovering: false,
            keyboard: false,
            pages: Vec::new(),
            page_ids: Vec::new(),
            current: 0,
            battery,
            battery_fill: Spring::new(battery_fraction(&battery), 140.0, 22.0),
            charge: None,
            charge_display: None,
            charge_t: Spring::new(0.0, 280.0, 26.0),
            minute: GetLocalTime().wMinute,
            mascot: Mascot::new(),
            mascot_enabled: store::read_kv(SETTINGS_FILE).get("mascot").map_or(true, |v| v != "0"),
            mascot_last: Instant::now(),
            waker,
            minimal: false,
            updates_enabled: true,
            update_countdown: 10,
            disabled: Vec::new(),
            activity: None,
            peeks: VecDeque::new(),
            peek: None,
            peek_display: None,
            dragging: false,
            pinned: false,
            card_hover: None,
            background: 0,
            background_chosen: true,
            background_preview: None,
            size: 0,
            size_hover: None,
            win_px: (px_w, px_h),
            picker_open: false,
            overview_cards: None,
            card_scales: Vec::new(),
            card_editing: false,
            chip_hover: None,
            controls: crate::controls::Controls::new(),
            swipe_acc: 0.0,
            swipe_at: None,
            wheel_down: 0.0,
            wheel_up: 0.0,
            wheel_at: None,
            controls_return: None,
            hotkeys: false,
            desktop_clock: None,
        };
        app.reload_settings();
        app.width.snap(app.width.target);
        app.height.snap(app.height.target);
        app.place_window();
        // Development aid: `ADA_TEST_CHARGE=1` plays the plug-in celebration
        // at startup (combine with `ADA_TEST_BATTERY=64` on a desktop).
        if std::env::var_os("ADA_TEST_CHARGE").is_some() {
            app.start_charge();
        }
        APP.with(|cell| *cell.borrow_mut() = Some(app));

        add_tray_icon(hwnd);
        // OLE drop target: gives drag-over feedback (expand to the shelf) and
        // accepts links; WM_DROPFILES stays as a fallback if this fails.
        let _ = RegisterDragDrop(hwnd, &droptarget::create(Box::new(ShellDrop)));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, TIMER_TICK, 1000, None);
        SetTimer(hwnd, TIMER_MASCOT, 500, None);
        // Development aid: `ADA_TEST_PEEK=1` shows a sample peek at startup.
        if std::env::var_os("ADA_TEST_PEEK").is_some() {
            worker::peek(Peek {
                icon: "\u{1F44B}".to_string(),
                emoji: true,
                accent: theme::BLUE,
                title: "Merhaba!".to_string(),
                body: "This is a sample peek from Ada".to_string(),
                seconds: 4.0,
                action: None,
            });
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_preference_falls_back_to_primary() {
        let monitor = |device: &str, primary| Monitor {
            handle: HMONITOR::default(),
            rect: RECT::default(),
            device: device.to_string(),
            primary,
        };
        let monitors = [monitor("secondary", false), monitor("primary", true)];
        let selected = |device| selected_monitor(&monitors, device).map(|m| m.device.as_str());
        assert_eq!(selected(Some("secondary")), Some("secondary"));
        assert_eq!(selected(Some("disconnected")), Some("primary"));
        assert_eq!(selected(None), Some("primary"));
    }

    #[test]
    fn battery_colors_follow_level_and_power() {
        let at = |percent, plugged| Battery { percent, plugged };
        assert_eq!(battery_color(&at(Some(50), true)), theme::CHARGE_GREEN);
        assert_eq!(battery_color(&at(Some(15), false)), theme::DANGER);
        assert_eq!(battery_color(&at(Some(30), false)), theme::WARN);
        assert_eq!(battery_color(&at(Some(31), false)), theme::TEXT);
        assert_eq!(battery_color(&at(None, false)), theme::TEXT);
    }

    #[test]
    fn battery_fraction_maps_percent() {
        let at = |percent| Battery { percent, plugged: false };
        assert_eq!(battery_fraction(&at(None)), 0.0);
        assert!((battery_fraction(&at(Some(42))) - 0.42).abs() < 1e-6);
        assert_eq!(battery_fraction(&at(Some(100))), 1.0);
    }
}
