//! Controls panel: a quick-settings overlay drawn on the Overview.

pub mod audio;
pub mod brightness;
pub mod power;
pub mod radios;

use std::time::{Duration, Instant};

use ada_core::gfx::{Align, Color, DrawCtx, Point, Rect, TextStyle, Weight};
use ada_core::pages::Mouse;
use crate::notch_theme as theme;

pub use self::audio::AudioMixer;
pub use self::brightness::Brightness;
pub use self::radios::Radios;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    None,
    Tile(usize),
    BrightnessTrack,
    VolumeTrack,
    VolumeIcon,
    AppsButton,
    AppRow(usize),
    AppSlider(usize),
    AppMute(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drag {
    Brightness,
    Volume,
    App(usize),
}

pub struct Controls {
    pub open: bool,
    pub audio: AudioMixer,
    pub brightness: Brightness,
    pub radios: Radios,
    pub keep_awake: bool,
    pub energy_saver: bool,
    pub apps_open: bool,
    pub apps_scroll: f32,
    pub hover: Option<Hit>,
    pub drag: Option<Drag>,
    pub last_refresh: Instant,
    /// Brightness to re-apply after a power-scheme change (Windows schemes can
    /// reset the display level): level, when, stage.
    brightness_hold: Option<(u8, Instant, u8)>,
}

impl Controls {
    pub fn new() -> Self {
        Self {
            open: false,
            audio: AudioMixer::new(),
            brightness: Brightness::new(),
            radios: Radios::new(),
            keep_awake: false,
            energy_saver: power::energy_saver_on(),
            apps_open: false,
            apps_scroll: 0.0,
            hover: None,
            drag: None,
            last_refresh: Instant::now(),
            brightness_hold: None,
        }
    }

    pub fn is_open(&self) -> bool { self.open }

    pub fn open_panel(&mut self) {
        self.open = true;
        self.apps_open = false;
        self.hover = None;
        self.drag = None;
        self.audio.refresh();
        self.audio.refresh_mic();
        self.brightness.refresh();
        self.radios.refresh();
        self.energy_saver = power::energy_saver_on();
        self.last_refresh = Instant::now();
    }

    pub fn close_panel(&mut self) {
        self.open = false;
        self.apps_open = false;
        self.hover = None;
        self.drag = None;
    }

    pub fn tick(&mut self) -> bool {
        if !self.open { return false; }
        let mut redraw = false;
        self.brightness.poll();
        self.radios.poll();
        // Windows applies a power scheme's own display brightness shortly after
        // the switch, which can undo a low brightness. Re-apply the level the
        // user had before toggling.
        if let Some((level, at, stage)) = self.brightness_hold {
            let delay = if stage == 0 { 400 } else { 1200 };
            if at.elapsed() >= Duration::from_millis(delay) {
                if self.brightness.available() && self.brightness.current() != Some(level) {
                    self.brightness.set(level);
                    self.brightness.flush();
                    redraw = true;
                }
                self.brightness_hold = if stage == 0 {
                    Some((level, Instant::now(), 1))
                } else {
                    None
                };
            }
        }
        if self.last_refresh.elapsed().as_millis() >= 1000 {
            self.last_refresh = Instant::now();
            self.audio.refresh();
            self.audio.refresh_mic();
            self.brightness.refresh();
            self.radios.refresh();
            self.energy_saver = power::energy_saver_on();
            redraw = true;
        }
        redraw
    }

    // ----- Layout helpers -----

    fn tile_icons() -> [&'static str; 6] {
        ["\u{E701}", "\u{E702}", "\u{E709}", "\u{E945}", "\u{E720}", "\u{E7F4}"]
    }

    fn tile_labels(&self) -> [String; 6] {
        [
            "Wi-Fi".to_string(),
            "Bluetooth".to_string(),
            "Airplane mode".to_string(),
            "Energy saver".to_string(),
            if self.audio.mic_muted() { "Mic muted".to_string() } else { "Mic".to_string() },
            if self.keep_awake { "Awake".to_string() } else { "Keep awake".to_string() },
        ]
    }

    fn tile_active(&self, i: usize) -> bool {
        match i {
            0 => self.radios.wifi() == Some(true),
            1 => self.radios.bluetooth() == Some(true),
            2 => self.radios.airplane_on(),
            3 => self.energy_saver,
            4 => self.audio.mic_muted(),
            5 => self.keep_awake,
            _ => false,
        }
    }

    fn tile_available(&self, i: usize) -> bool {
        match i {
            0 => self.radios.wifi().is_some(),
            1 => self.radios.bluetooth().is_some(),
            _ => true,
        }
    }

    fn tiles(&self, area: Rect) -> [Rect; 6] {
        let gap = 8.0;
        let tw = (area.w - 5.0 * gap) / 6.0;
        let th = 64.0;
        let mut out = [Rect::default(); 6];
        for i in 0..6 {
            out[i] = Rect::new(area.x + i as f32 * (tw + gap), area.y, tw, th);
        }
        out
    }

    fn divider_y(&self, area: Rect) -> f32 {
        area.y + 64.0 + 8.0
    }

    fn brightness_row(&self, area: Rect) -> Rect {
        Rect::new(area.x, self.divider_y(area) + 8.0, area.w, 30.0)
    }

    fn volume_row(&self, area: Rect) -> Rect {
        Rect::new(area.x, self.brightness_row(area).bottom() + 8.0, area.w, 30.0)
    }

    fn brightness_track(&self, row: Rect) -> Rect {
        Rect::new(row.x + 26.0, row.y + 13.0, row.w - 26.0 - 48.0, 4.0)
    }

    fn volume_track(&self, row: Rect) -> Rect {
        Rect::new(row.x + 26.0, row.y + 13.0, row.w - 26.0 - 48.0 - 62.0, 4.0)
    }

    /// A slider's clickable band: the thin track plus generous padding, so the
    /// 4 DIP line is easy to grab.
    fn slider_hit(track: Rect, row: Rect) -> Rect {
        Rect::new(track.x - 8.0, row.y + 2.0, track.w + 16.0, row.h - 4.0)
    }

    fn brightness_value_box(&self, row: Rect) -> Rect {
        Rect::new(row.right() - 44.0, row.y + 8.0, 40.0, 16.0)
    }

    fn volume_value_box(&self, row: Rect) -> Rect {
        Rect::new(row.right() - 106.0, row.y + 8.0, 40.0, 16.0)
    }

    fn apps_button(&self, row: Rect) -> Rect {
        Rect::new(row.right() - 60.0, row.y + 3.0, 58.0, 24.0)
    }

    /// The apps list replaces the tile/slider area above the volume row while
    /// it is open, so rows never spill outside the notch.
    fn popover(&self, area: Rect, volume_row: Rect) -> Rect {
        let h = (volume_row.y - 4.0 - area.y).max(40.0);
        Rect::new(area.x, area.y, area.w, h)
    }

    fn app_row(&self, pop: Rect, index: usize) -> Rect {
        Rect::new(pop.x + 4.0, pop.y + 4.0 + index as f32 * 28.0, pop.w - 8.0, 26.0)
    }

    fn app_track(pop: Rect, index: usize) -> Rect {
        Rect::new(pop.right() - 170.0, pop.y + 16.0 + index as f32 * 28.0, 95.0, 4.0)
    }

    fn app_value(pop: Rect, index: usize) -> Rect {
        Rect::new(pop.right() - 72.0, pop.y + 10.0 + index as f32 * 28.0, 30.0, 16.0)
    }

    fn app_mute(pop: Rect, index: usize) -> Rect {
        Rect::new(pop.right() - 36.0, pop.y + 10.0 + index as f32 * 28.0, 18.0, 16.0)
    }

    // ----- Drawing -----

    pub fn draw(&self, ctx: &mut DrawCtx, area: Rect, _dx: f32) {
        // Tiles
        let tiles = self.tiles(area);
        let icons = Self::tile_icons();
        let labels = self.tile_labels();
        for i in 0..6 {
            let r = tiles[i];
            let avail = self.tile_available(i);
            let active = self.tile_active(i);
            let fill = if !avail {
                theme::CARD.with_alpha(0.4)
            } else if i == 4 && active {
                theme::DANGER
            } else if active {
                theme::TEXT
            } else {
                theme::CARD
            };
            ctx.fill_rect(r, 14.0, fill);
            let icon_color = if (active && i != 4) || (!avail) {
                if active && i != 4 { theme::BG } else { theme::TEXT }
            } else {
                theme::TEXT
            };
            // icon
            let icon_rect = Rect::new(r.x, r.y + 10.0, r.w, 22.0);
            ctx.text(icons[i], icon_rect, TextStyle::icon(18.0, icon_color).align(Align::Center));
            // label
            let label_color = if active && i != 4 { theme::BG } else { theme::TEXT };
            let label_rect = Rect::new(r.x, r.y + 38.0, r.w, 16.0);
            ctx.text(&labels[i], label_rect, TextStyle::new(10.5, Weight::Medium, label_color).align(Align::Center));
            // hover
            if self.hover == Some(Hit::Tile(i)) && avail {
                ctx.stroke_rect(r, 14.0, theme::TEXT.with_alpha(0.3), 1.0, false);
            }
        }

        // Divider
        let dy = self.divider_y(area);
        ctx.line(Point { x: area.x, y: dy }, Point { x: area.right(), y: dy }, theme::TEXT.with_alpha(0.12), 1.0);

        // Brightness row
        let br = self.brightness_row(area);
        self.draw_slider_row(ctx, br, "\u{E706}", self.brightness.current().unwrap_or(0) as f32, self.brightness.available(), true);

        // Volume row (speaker icon doubles as the mute toggle)
        let vr = self.volume_row(area);
        let vol_icon = if self.audio.master_muted() { "\u{E74F}" } else { "\u{E767}" };
        self.draw_slider_row(ctx, vr, vol_icon, self.audio.master_volume() * 100.0, true, false);

        // Apps button on volume row
        let ab = self.apps_button(vr);
        let fill = if self.apps_open { theme::CARD_HOVER } else { theme::CARD };
        ctx.fill_rect(ab, 6.0, fill);
        ctx.stroke_rect(ab, 6.0, theme::TEXT.with_alpha(0.2), 1.0, false);
        let chev = if self.apps_open { "\u{E70E}" } else { "\u{E70D}" };
        // "Apps" in the UI font, the chevron from the icon font (a private-use
        // glyph renders as a box in Segoe UI).
        let label = Rect::new(ab.x + 8.0, ab.y, ab.w - 26.0, ab.h);
        ctx.text("Apps", label, TextStyle::new(10.5, Weight::Medium, theme::TEXT).align(Align::Center));
        let chev_rect = Rect::new(ab.right() - 17.0, ab.y, 13.0, ab.h);
        ctx.text(chev, chev_rect, TextStyle::icon(9.0, theme::TEXT));

        // Popover (replaces the tile/slider area while open)
        if self.apps_open {
            let pop = self.popover(area, vr);
            // shadow
            ctx.fill_rect(pop.offset(2.0, 2.0), 10.0, Color::rgba(0.0, 0.0, 0.0, 0.4));
            ctx.fill_rect(pop, 10.0, Color::rgba(0.10, 0.10, 0.12, 0.98));
            ctx.stroke_rect(pop, 10.0, theme::TEXT.with_alpha(0.18), 1.0, false);

            let row_h = 28.0;
            let max_rows = (pop.h / row_h) as usize;
            let scroll = self.apps_scroll as usize;
            let sessions = self.audio.sessions();
            let end = (scroll + max_rows).min(sessions.len());
            for idx in scroll..end {
                let s = &sessions[idx];
                let view = idx - scroll;
                let row_rect = self.app_row(pop, view);
                if self.hover == Some(Hit::AppRow(view)) {
                    ctx.fill_rect(row_rect, 6.0, theme::CARD_HOVER);
                }
                // avatar
                let av = Rect::new(row_rect.x + 6.0, row_rect.y + 4.0, 18.0, 18.0);
                ctx.fill_rect(av, 9.0, theme::CARD_HOVER);
                let initial = s.name.chars().next().unwrap_or('?').to_string();
                ctx.text(&initial, av, TextStyle::new(10.0, Weight::Bold, theme::TEXT).align(Align::Center));
                // name
                let track = Self::app_track(pop, view);
                let name_rect = Rect::new(av.right() + 8.0, row_rect.y + 5.0, track.x - av.right() - 16.0, 16.0);
                ctx.push_clip(name_rect);
                let name_color = if s.active { theme::TEXT } else { theme::TEXT_DIM };
                ctx.text(&s.name, name_rect, TextStyle::new(11.0, Weight::Medium, name_color));
                ctx.pop_clip();
                // slider track
                ctx.fill_rect(track, 2.0, theme::TEXT.with_alpha(0.18));
                let fillw = track.w * s.volume.clamp(0.0, 1.0);
                ctx.fill_rect(Rect::new(track.x, track.y, fillw, track.h), 2.0, theme::TEXT);
                let knob = Point { x: track.x + fillw, y: track.center().y };
                ctx.fill_circle(knob, 6.0, theme::TEXT);
                // value
                let val_rect = Self::app_value(pop, view);
                ctx.text(&format!("{:.0}", s.volume * 100.0), val_rect, TextStyle::new(10.0, Weight::Regular, theme::TEXT_DIM).align(Align::Right));
                // mute button
                let mute_rect = Self::app_mute(pop, view);
                let micon = if s.muted { "\u{E74F}" } else { "\u{E767}" };
                let mcolor = if s.muted { theme::DANGER } else { theme::TEXT };
                ctx.text(micon, mute_rect, TextStyle::icon(11.0, mcolor));
            }
            if sessions.is_empty() {
                ctx.text("No audio sessions", pop, TextStyle::new(11.0, Weight::Regular, theme::TEXT_DIM).align(Align::Center));
            }
        }
    }

    fn draw_slider_row(&self, ctx: &mut DrawCtx, row: Rect, icon: &str, value: f32, available: bool, brightness: bool) {
        // leading icon
        let icon_rect = Rect::new(row.x + 2.0, row.y + 7.0, 16.0, 16.0);
        ctx.text(icon, icon_rect, TextStyle::icon(14.0, if available { theme::TEXT } else { theme::TEXT_DIM }));
        // track
        let track = if brightness { self.brightness_track(row) } else { self.volume_track(row) };
        ctx.fill_rect(track, 2.0, theme::TEXT.with_alpha(0.18));
        if available {
            let fillw = track.w * (value / 100.0).clamp(0.0, 1.0);
            ctx.fill_rect(Rect::new(track.x, track.y, fillw, track.h), 2.0, theme::TEXT);
            let knob = Point { x: track.x + fillw, y: track.center().y };
            ctx.fill_circle(knob, 7.0, theme::TEXT);
            ctx.fill_circle(knob, 4.0, theme::BG);
        }
        // value box
        let vb = if brightness { self.brightness_value_box(row) } else { self.volume_value_box(row) };
        let label = if available { format!("{value:.0}") } else { "--".to_string() };
        let color = if available { theme::TEXT } else { theme::TEXT_DIM };
        ctx.text(&label, vb, TextStyle::new(11.5, Weight::Semibold, color).align(Align::Right));
    }

    // ----- Input -----

    pub fn on_mouse(&mut self, ev: Mouse, body: Rect) -> bool {
        let area = body;
        match ev {
            Mouse::Move(pt) => {
                // dragging
                if let Some(drag) = self.drag {
                    match drag {
                        Drag::Brightness => {
                            let track = self.brightness_track(self.brightness_row(area));
                            let v = ((pt.x - track.x) / track.w * 100.0).clamp(0.0, 100.0);
                            self.brightness_hold = None;
                            self.brightness.set(v as u8);
                        }
                        Drag::Volume => {
                            let track = self.volume_track(self.volume_row(area));
                            let v = ((pt.x - track.x) / track.w * 100.0).clamp(0.0, 100.0);
                            self.audio.set_master_volume(v / 100.0);
                        }
                        Drag::App(view) => {
                            let scroll = self.apps_scroll as usize;
                            let idx = scroll + view;
                            let n = self.audio.sessions().len();
                            if idx < n {
                                let pop = self.popover(area, self.volume_row(area));
                                let track = Self::app_track(pop, view);
                                let v = ((pt.x - track.x) / track.w).clamp(0.0, 1.0);
                                self.audio.set_session_volume(idx, v);
                            }
                        }
                    }
                    return true;
                }
                // hover
                let new_hover = match self.hit_test(pt, area) {
                    Hit::None => None,
                    hit => Some(hit),
                };
                if new_hover != self.hover {
                    self.hover = new_hover;
                    return true;
                }
                false
            }
            Mouse::Down(pt) => {
                let h = self.hit_test(pt, area);
                match h {
                    Hit::Tile(i) => {
                        if !self.tile_available(i) {
                            // open settings
                            return false;
                        }
                        match i {
                            0 => {
                                let cur = self.radios.wifi().unwrap_or(false);
                                self.radios.set(radios::RadioKind::Wifi, !cur);
                            }
                            1 => {
                                let cur = self.radios.bluetooth().unwrap_or(false);
                                self.radios.set(radios::RadioKind::Bluetooth, !cur);
                            }
                            2 => self.radios.set_airplane(!self.radios.airplane_on()),
                            3 => {
                                let level = self.brightness.current();
                                self.energy_saver = !self.energy_saver;
                                power::set_energy_saver(self.energy_saver);
                                if let Some(level) = level {
                                    self.brightness.set(level);
                                    self.brightness.flush();
                                    self.brightness_hold = Some((level, Instant::now(), 0));
                                }
                            }
                            4 => {
                                self.audio.set_mic_mute(!self.audio.mic_muted());
                            }
                            5 => {
                                self.keep_awake = !self.keep_awake;
                                power::keep_awake(self.keep_awake);
                            }
                            _ => {}
                        }
                        self.hover = Some(h);
                        true
                    }
                    Hit::BrightnessTrack => {
                        if !self.brightness.available() {
                            return false;
                        }
                        let track = self.brightness_track(self.brightness_row(area));
                        let v = ((pt.x - track.x) / track.w * 100.0).clamp(0.0, 100.0);
                        self.brightness_hold = None;
                        self.brightness.set(v as u8);
                        self.drag = Some(Drag::Brightness);
                        true
                    }
                    Hit::VolumeIcon => {
                        self.audio.set_master_mute(!self.audio.master_muted());
                        true
                    }
                    Hit::VolumeTrack => {
                        let track = self.volume_track(self.volume_row(area));
                        let v = ((pt.x - track.x) / track.w * 100.0).clamp(0.0, 100.0);
                        self.audio.set_master_volume(v / 100.0);
                        self.drag = Some(Drag::Volume);
                        true
                    }
                    Hit::AppsButton => {
                        self.apps_open = !self.apps_open;
                        self.apps_scroll = 0.0;
                        true
                    }
                    Hit::AppMute(i) => {
                        let sessions = self.audio.sessions();
                        let scroll = self.apps_scroll as usize;
                        let idx = scroll + i;
                        if idx < sessions.len() {
                            self.audio.set_session_mute(idx, !sessions[idx].muted);
                        }
                        true
                    }
                    Hit::AppSlider(i) => {
                        let pop = self.popover(area, self.volume_row(area));
                        let track = Self::app_track(pop, i);
                        let v = ((pt.x - track.x) / track.w).clamp(0.0, 1.0);
                        let idx = self.apps_scroll as usize + i;
                        self.audio.set_session_volume(idx, v);
                        self.drag = Some(Drag::App(i));
                        true
                    }
                    Hit::AppRow(_) => true,
                    Hit::None => {
                        if self.apps_open {
                            self.apps_open = false;
                            true
                        } else {
                            false
                        }
                    }
                }
            }
            Mouse::Up(_) => {
                if self.drag.is_some() {
                    self.brightness.flush();
                    self.drag = None;
                    return true;
                }
                false
            }
            Mouse::Leave => {
                self.hover = None;
                self.drag = None;
                false
            }
            Mouse::Wheel(pt, delta) => {
                if self.apps_open {
                    let pop = self.popover(area, self.volume_row(area));
                    if pop.contains(pt) {
                        let max_rows = (pop.h / 28.0) as usize;
                        let max_scroll =
                            self.audio.sessions().len().saturating_sub(max_rows) as f32;
                        self.apps_scroll =
                            (self.apps_scroll - delta).clamp(0.0, max_scroll);
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn hit_test(&self, pt: Point, area: Rect) -> Hit {
        let vr = self.volume_row(area);
        if self.apps_button(vr).contains(pt) {
            return Hit::AppsButton;
        }

        if self.apps_open {
            let pop = self.popover(area, vr);
            if pop.contains(pt) {
                let row_h = 28.0;
                let max_rows = (pop.h / row_h) as usize;
                let scroll = self.apps_scroll as usize;
                let visible = self.audio.sessions().len().saturating_sub(scroll).min(max_rows);
                for view in 0..visible {
                    if self.app_row(pop, view).contains(pt) {
                        if Self::app_mute(pop, view).contains(pt) {
                            return Hit::AppMute(view);
                        }
                        if Self::slider_hit(Self::app_track(pop, view), self.app_row(pop, view))
                            .contains(pt)
                        {
                            return Hit::AppSlider(view);
                        }
                        return Hit::AppRow(view);
                    }
                }
                return Hit::None;
            }
            // While the list is open only the volume row stays interactive.
            if Rect::new(vr.x, vr.y, 24.0, vr.h).contains(pt) {
                return Hit::VolumeIcon;
            }
            if Self::slider_hit(self.volume_track(vr), vr).contains(pt) {
                return Hit::VolumeTrack;
            }
            return Hit::None;
        }

        let tiles = self.tiles(area);
        for i in 0..6 {
            if tiles[i].contains(pt) && self.tile_available(i) {
                return Hit::Tile(i);
            }
        }
        let br = self.brightness_row(area);
        let btrack = self.brightness_track(br);
        if Self::slider_hit(btrack, br).contains(pt) {
            return Hit::BrightnessTrack;
        }
        if Rect::new(vr.x, vr.y, 24.0, vr.h).contains(pt) {
            return Hit::VolumeIcon;
        }
        if Self::slider_hit(self.volume_track(vr), vr).contains(pt) {
            return Hit::VolumeTrack;
        }
        Hit::None
    }
}
