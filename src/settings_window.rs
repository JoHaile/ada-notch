//! Separate "Ada Settings" window (not inside the notch).
//!
//! Per-feature controls in their own window:
//!   - **on / off**  -> `disabled` (comma-separated page ids; unchanged key)
//!   - **order**     -> `feature_order` (comma-separated page ids; unknown ids skipped)
//!   - **size**      -> `size_<id>` per feature, a 0.6..1.8 multiplier on Overview
//!                      card width (default 1.0); `+`/`-` step 0.1
//!
//! Every change writes `settings.txt` atomically and asks the shell to
//! `ReloadSettings`. The in-notch Settings page still exists for app flags.

use windows::core::{w, PCWSTR, Result};
use windows::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use ada_core::gfx::{Align, Gfx, Rect, TextStyle, Weight};
use ada_core::pages::{self, DISABLED_KEY, SETTINGS_ID};
use ada_core::store;
use ada_core::theme;
use ada_core::worker::{self, ShellCmd};

const CLASS_NAME: PCWSTR = w!("AdaSettings");
const WINDOW_W: f32 = 560.0;
const WINDOW_H: f32 = 520.0;
const ROW_H: f32 = 38.0;
const TOP: f32 = 64.0;
const PAD: f32 = 16.0;
const BTN: f32 = 24.0;

/// Settings keys.
pub const FEATURE_ORDER_KEY: &str = "feature_order";
pub const SIZE_PREFIX: &str = "size_";
const MIN_SCALE: f32 = 0.6;
const MAX_SCALE: f32 = 1.8;
const SCALE_STEP: f32 = 0.1;
const SETTINGS_FILE: &str = "settings.txt";
const DEFAULT_DISABLED_ID: &str = "claude";

struct FeatureRow {
    id: &'static str,
    label: &'static str,
    enabled: bool,
    size: f32,
}

enum Hit {
    Toggle(&'static str),
    Up(&'static str),
    Down(&'static str),
    SizeDown(&'static str),
    SizeUp(&'static str),
}

struct State {
    hwnd: HWND,
    gfx: Gfx,
    scale: f32,
    scroll: f32,
    rows: Vec<FeatureRow>,
    hits: Vec<(Rect, Hit)>,
    hover: Option<usize>,
}

// ---------------------------------------------------------------------------
// Persistence helpers (shared shape with the shell)
// ---------------------------------------------------------------------------

/// `feature_order` parsed to ids, then any known ids appended in default order.
pub fn ordered_ids(settings: &std::collections::BTreeMap<String, String>) -> Vec<&'static str> {
    let known: Vec<&'static str> = pages::ALL_FEATURES.iter().map(|f| f.id).collect();
    let mut out: Vec<&'static str> = Vec::new();
    if let Some(order) = settings.get(FEATURE_ORDER_KEY) {
        for id in order.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if known.contains(&id) && !out.contains(&id) {
                if let Some(k) = known.iter().find(|k| **k == id) {
                    out.push(k);
                }
            }
        }
    }
    for id in &known {
        if !out.contains(id) {
            out.push(id);
        }
    }
    out
}

pub fn size_key(id: &str) -> String {
    format!("{SIZE_PREFIX}{id}")
}

pub fn clamp_scale(v: f32) -> f32 {
    (v.clamp(MIN_SCALE, MAX_SCALE) * 10.0).round() / 10.0
}

/// Current size multiplier for a feature id (`size_<id>`, default 1.0).
pub fn feature_size(settings: &std::collections::BTreeMap<String, String>, id: &str) -> f32 {
    settings
        .get(&size_key(id))
        .and_then(|v| v.trim().parse::<f32>().ok())
        .map(clamp_scale)
        .unwrap_or(1.0)
}

fn disabled_set(settings: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    settings
        .get(DISABLED_KEY)
        .map(|v| v.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        // Match the shell: a fresh config starts with claude disabled.
        .unwrap_or_else(|| vec![DEFAULT_DISABLED_ID.to_string()])
}

fn load_rows() -> Vec<FeatureRow> {
    let settings = store::read_kv(SETTINGS_FILE);
    let order = ordered_ids(&settings);
    let off = disabled_set(&settings);
    order
        .into_iter()
        .filter(|id| *id != SETTINGS_ID)
        .filter_map(|id| {
            let f = pages::ALL_FEATURES.iter().find(|f| f.id == id)?;
            Some(FeatureRow {
                id: f.id,
                label: f.label,
                enabled: !off.iter().any(|x| x == id),
                size: feature_size(&settings, id),
            })
        })
        .collect()
}

fn persist(edit: impl FnOnce(&mut std::collections::BTreeMap<String, String>)) {
    let _ = store::update_kv(SETTINGS_FILE, edit);
    worker::send(ShellCmd::ReloadSettings);
}

fn set_disabled(id: &str, disabled: bool) {
    persist(|s| {
        let mut list = disabled_set(s);
        list.retain(|x| x != id);
        if disabled {
            list.push(id.to_string());
        }
        s.insert(DISABLED_KEY.to_string(), list.join(","));
    });
}

fn set_order(rows: &[FeatureRow]) {
    let value = rows.iter().map(|r| r.id).collect::<Vec<_>>().join(",");
    persist(|s| {
        s.insert(FEATURE_ORDER_KEY.to_string(), value.clone());
    });
}

fn set_size(id: &str, size: f32) {
    let key = size_key(id);
    let val = format!("{:.1}", clamp_scale(size));
    persist(|s| {
        s.insert(key.clone(), val.clone());
    });
}

// ---------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------

/// Opens (or focuses) the separate settings window.
pub fn open() -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS_NAME,
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(std::ptr::null_mut()),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(windows::core::Error::from_win32());
        }
        let scale = (GetDpiForWindow(GetDesktopWindow()) as f32 / 96.0).max(1.0);
        let px_w = (WINDOW_W * scale).round() as i32;
        let px_h = (WINDOW_H * scale).round() as i32;
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            CLASS_NAME,
            w!("Ada Settings"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            px_w,
            px_h,
            None,
            None,
            instance,
            None,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        Ok(())
    }
}

fn client_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    r
}

impl State {
    fn layout_width(&self) -> f32 {
        let r = client_rect(self.hwnd);
        ((r.right - r.left) as f32 / self.scale).max(1.0)
    }

    fn view_height(&self) -> f32 {
        let r = client_rect(self.hwnd);
        ((r.bottom - r.top) as f32 / self.scale - TOP).max(1.0)
    }

    fn content_height(&self) -> f32 {
        self.rows.len() as f32 * ROW_H + PAD
    }

    fn clamp_scroll(&mut self) {
        let max = (self.content_height() - self.view_height()).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max);
    }

    fn render(&mut self) {
        self.clamp_scroll();
        self.hits.clear();
        let width = self.layout_width();
        let scroll = self.scroll;
        let hover = self.hover;
        let rows = &self.rows;
        let mut hits = std::mem::take(&mut self.hits);

        // Snapshot rows for the closure.
        let snapshot: Vec<FeatureRow> = rows.iter().map(|r| FeatureRow { id: r.id, label: r.label, enabled: r.enabled, size: r.size }).collect();
        let header_w = width;

        let _ = self.gfx.frame(|ctx| {
            // header
            ctx.fill_rect(Rect::new(0.0, 0.0, header_w, TOP - 6.0), 0.0, theme::CARD);
            ctx.text("Ada Settings", Rect::new(PAD, 10.0, header_w - PAD * 2.0, 24.0), TextStyle::new(16.0, Weight::Bold, theme::TEXT));
            ctx.text("Features — on/off · order · size (Overview card width)", Rect::new(PAD, 32.0, header_w - PAD * 2.0, 18.0), TextStyle::new(10.5, Weight::Regular, theme::TEXT_DIM));
            ctx.push_clip(Rect::new(0.0, TOP, header_w, 100000.0));
            for (i, row) in snapshot.iter().enumerate() {
                let y = TOP + i as f32 * ROW_H - scroll;
                let row_rect = Rect::new(PAD, y, header_w - PAD * 2.0, ROW_H - 6.0);
                if hover == Some(i) {
                    ctx.fill_rect(row_rect, 8.0, theme::CARD_HOVER);
                } else {
                    ctx.fill_rect(row_rect, 8.0, theme::CARD);
                }
                // toggle box
                let box_r = Rect::new(row_rect.x + 8.0, y + 8.0, 18.0, 18.0);
                ctx.stroke_rect(box_r, 4.0, theme::BORDER, 1.5, true);
                if row.enabled {
                    ctx.fill_rect(box_r.inset(3.0, 3.0), 2.0, theme::ACCENT);
                }
                // label
                ctx.text(row.label, Rect::new(box_r.right() + 10.0, y, 200.0, ROW_H - 6.0), TextStyle::new(13.0, Weight::Medium, if row.enabled { theme::TEXT } else { theme::TEXT_FAINT }));

                // order buttons
                let up = Rect::new(row_rect.right() - BTN * 3.0 - 96.0, y + 6.0, BTN, BTN);
                let down = Rect::new(up.right() + 4.0, y + 6.0, BTN, BTN);
                btn(ctx, up, "↑");
                btn(ctx, down, "↓");

                // size buttons
                let minus = Rect::new(row_rect.right() - BTN * 2.0 - 48.0 + 4.0, y + 6.0, BTN, BTN);
                let plus = Rect::new(minus.right() + 4.0, y + 6.0, BTN, BTN);
                btn(ctx, minus, "−");
                btn(ctx, plus, "+");
                let sz = format!("{:.1}×", row.size);
                ctx.text(&sz, Rect::new(minus.x - 44.0, y + 6.0, 42.0, BTN), TextStyle::new(11.0, Weight::Regular, theme::TEXT_DIM).align(Align::Right));

                // record hits (clip-aware: still test manually later)
                hits.push((box_r, Hit::Toggle(row.id)));
                hits.push((up, Hit::Up(row.id)));
                hits.push((down, Hit::Down(row.id)));
                hits.push((minus, Hit::SizeDown(row.id)));
                hits.push((plus, Hit::SizeUp(row.id)));
            }
            ctx.pop_clip();
        });

        self.hits = hits;
    }

    fn on_click(&mut self, x: f32, y: f32) {
        // last match wins; buttons are laid out after row bg; just scan reverse
        for (r, hit) in self.hits.iter().rev() {
            if x >= r.x && x <= r.right() && y >= r.y && y <= r.bottom() {
                // ignore clicks in header area
                if y < TOP {
                    return;
                }
                match hit {
                    Hit::Toggle(id) => {
                        let cur = self.rows.iter().find(|r| r.id == *id).map(|r| r.enabled).unwrap_or(true);
                        set_disabled(id, cur);
                        self.refresh();
                    }
                    Hit::Up(id) => self.move_row(id, -1),
                    Hit::Down(id) => self.move_row(id, 1),
                    Hit::SizeDown(id) => {
                        let cur = self.rows.iter().find(|r| r.id == *id).map(|r| r.size).unwrap_or(1.0);
                        set_size(id, cur - SCALE_STEP);
                        self.refresh();
                    }
                    Hit::SizeUp(id) => {
                        let cur = self.rows.iter().find(|r| r.id == *id).map(|r| r.size).unwrap_or(1.0);
                        set_size(id, cur + SCALE_STEP);
                        self.refresh();
                    }
                }
                self.render();
                return;
            }
        }
    }

    fn move_row(&mut self, id: &str, dir: i32) {
        if let Some(pos) = self.rows.iter().position(|r| r.id == id) {
            let new = pos as i32 + dir;
            if new >= 0 && (new as usize) < self.rows.len() {
                self.rows.swap(pos, new as usize);
                // rebuild ordered id list from current order
                set_order(&self.rows);
                self.refresh();
            }
        }
    }

    fn refresh(&mut self) {
        self.rows = load_rows();
        self.clamp_scroll();
    }
}

fn btn(ctx: &mut ada_core::gfx::DrawCtx, r: Rect, label: &str) {
    ctx.fill_rect(r, 6.0, theme::CARD);
    ctx.stroke_rect(r, 6.0, theme::BORDER, 1.0, true);
    ctx.text(label, r, TextStyle::new(12.0, Weight::Bold, theme::TEXT).align(Align::Center));
}



extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        match msg {
            WM_CREATE => {
                let scale = (GetDpiForWindow(hwnd) as f32 / 96.0).max(1.0);
                let r = client_rect(hwnd);
                let px_w = (r.right - r.left).max(1);
                let px_h = (r.bottom - r.top).max(1);
                let gfx = match Gfx::new(hwnd, px_w as u32, px_h as u32, scale) {
                    Ok(g) => g,
                    Err(_) => return LRESULT(-1),
                };
                let state = Box::new(State {
                    hwnd,
                    gfx,
                    scale,
                    scroll: 0.0,
                    rows: load_rows(),
                    hits: Vec::new(),
                    hover: None,
                });
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                if !state_ptr.is_null() {
                    (*state_ptr).render();
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                if !state_ptr.is_null() {
                    let x = ((lparam.0 as i32) & 0xFFFF) as f32 / (*state_ptr).scale;
                    let y = (((lparam.0 as i32) >> 16) & 0xFFFF) as f32 / (*state_ptr).scale;
                    (*state_ptr).on_click(x, y);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if !state_ptr.is_null() {
                    let x = ((lparam.0 as i32) & 0xFFFF) as f32 / (*state_ptr).scale;
                    let y = (((lparam.0 as i32) >> 16) & 0xFFFF) as f32 / (*state_ptr).scale;
                    // hover = row index under cursor (rows only)
                    let s = &mut *state_ptr;
                    let row_idx = if y >= TOP {
                        let idx = ((y - TOP + s.scroll) / ROW_H) as usize;
                        if idx < s.rows.len() && x > PAD && x < s.layout_width() - PAD { Some(idx) } else { None }
                    } else {
                        None
                    };
                    if row_idx != s.hover {
                        s.hover = row_idx;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                if !state_ptr.is_null() {
                    let delta = ((wparam.0 as u32 >> 16) & 0xFFFF) as i16;
                    let s = &mut *state_ptr;
                    s.scroll -= (delta as f32 / 120.0) * ROW_H;
                    s.clamp_scroll();
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_DESTROY => {
                if !state_ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_ptr));
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
