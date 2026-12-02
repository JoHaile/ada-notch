//! Live CPU and memory usage, a CPU sparkline, and a compact hardware
//! dashboard: CPU model/cores/clock, GPU, system disk and uptime.

use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{
    GetLogicalProcessorInformation, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};
use windows::Win32::System::Threading::{GetActiveProcessorCount, GetSystemTimes, ALL_PROCESSOR_GROUPS};

use crate::gfx::{Align, Color, DrawCtx, Point, Rect, TextStyle, Weight};
use crate::pages::Page;
use crate::theme;
use crate::worker::Waker;

const SPARK_CAP: usize = 60;
const CARD_SPARK: usize = 40;
const CARD_ACCENT: Color = Color::rgba(0.10, 0.85, 0.65, 1.0);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const CPU_KEY: &str = "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0";
const GPU_CLASS_KEY: &str =
    "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";

#[derive(Clone, Copy)]
struct RamStats {
    percent: f32,
}

#[derive(Clone, Copy)]
struct DiskStats {
    percent: f32,
}

struct Specs {
    cpu: String,
    generation: Option<String>,
    cores: u32,
    threads: u32,
    mhz: u32,
    gpu: Option<String>,
}

pub struct SystemPage {
    prev_times: Option<(u64, u64)>,
    cpu_pct: Option<f32>,
    history: [f32; SPARK_CAP],
    head: usize,
    len: usize,
    ram: Option<RamStats>,
    specs: Option<Specs>,
    disk: Option<DiskStats>,
    disk_at: Instant,
    uptime_ms: u64,
}

impl SystemPage {
    pub fn new(_waker: Waker) -> Self {
        Self {
            prev_times: read_cpu_times(),
            cpu_pct: None,
            history: [0.0; SPARK_CAP],
            head: 0,
            len: 0,
            ram: read_ram(),
            specs: read_specs(),
            disk: read_disk(),
            disk_at: Instant::now(),
            uptime_ms: unsafe { GetTickCount64() },
        }
    }

    fn push_sample(&mut self, value: f32) {
        self.history[self.head] = value;
        self.head = (self.head + 1) % SPARK_CAP;
        self.len = (self.len + 1).min(SPARK_CAP);
    }

    fn sample_at(&self, index: usize) -> f32 {
        if self.len == 0 {
            return 0.0;
        }
        let start = (self.head + SPARK_CAP - self.len) % SPARK_CAP;
        self.history[(start + index) % SPARK_CAP]
    }
}

impl Page for SystemPage {
    fn title(&self) -> String {
        "System".to_string()
    }

    fn tick(&mut self) -> bool {
        if let Some((idle, total)) = read_cpu_times() {
            if let Some((prev_idle, prev_total)) = self.prev_times {
                let d_idle = idle.saturating_sub(prev_idle);
                let d_total = total.saturating_sub(prev_total);
                if d_total > 0 {
                    let pct = (d_total.saturating_sub(d_idle)) as f32 / d_total as f32 * 100.0;
                    let pct = pct.clamp(0.0, 100.0);
                    self.cpu_pct = Some(pct);
                    self.push_sample(pct);
                }
            }
            self.prev_times = Some((idle, total));
        }
        if let Some(ram) = read_ram() {
            self.ram = Some(ram);
        }
        self.uptime_ms = unsafe { GetTickCount64() };
        if self.disk_at.elapsed() >= Duration::from_secs(60) {
            self.disk = read_disk();
            self.disk_at = Instant::now();
        }
        true
    }

    fn draw(&mut self, ctx: &mut DrawCtx, area: Rect) {
        if self.cpu_pct.is_none() && self.ram.is_none() && self.specs.is_none() {
            ctx.stroke_rect(area.inset(0.0, 2.0), 10.0, theme::BORDER, 1.0, true);
            ctx.text(
                "No system data yet",
                area,
                TextStyle::new(12.5, Weight::Medium, theme::TEXT_DIM).align(Align::Center),
            );
            return;
        }

        // Four gauges across the open space, hardware facts on the right.
        let (gauge_col, info_col) = area.split_left((area.w * 0.54).round());
        let ring_y = area.y + 31.0;
        let label_y = area.y + 57.0;
        let cpu_col = cpu_color(self.cpu_pct.unwrap_or(0.0));
        let disk_col = self
            .disk
            .map(|d| disk_color(d.percent))
            .unwrap_or(theme::TEXT_DIM);
        let uptime_col = Color::rgba(0.68, 0.55, 1.0, 1.0);
        let uptime_text = short_uptime(self.uptime_ms);
        let gauge_x = |i: usize| gauge_col.x + gauge_col.w * (i as f32 + 0.5) / 4.0;

        draw_gauge(
            ctx,
            Point { x: gauge_x(0), y: ring_y },
            "CPU",
            self.cpu_pct.map(|p| format!("{:.0}%", p.clamp(0.0, 100.0))).as_deref(),
            self.cpu_pct.map(|p| p / 100.0),
            cpu_col,
            label_y,
        );
        draw_gauge(
            ctx,
            Point { x: gauge_x(1), y: ring_y },
            "RAM",
            self.ram.map(|r| format!("{:.0}%", r.percent.clamp(0.0, 100.0))).as_deref(),
            self.ram.map(|r| r.percent / 100.0),
            theme::BLUE,
            label_y,
        );
        draw_gauge(
            ctx,
            Point { x: gauge_x(2), y: ring_y },
            "Disk",
            self.disk.map(|d| format!("{:.0}%", d.percent.clamp(0.0, 100.0))).as_deref(),
            self.disk.map(|d| d.percent / 100.0),
            disk_col,
            label_y,
        );
        draw_gauge(
            ctx,
            Point { x: gauge_x(3), y: ring_y },
            "Uptime",
            Some(uptime_text.as_str()),
            Some((self.uptime_ms % DAY_MS) as f32 / DAY_MS as f32),
            uptime_col,
            label_y,
        );

        // Hardware facts: model, generation/cores/clock, GPU.
        let info_x = info_col.x + 10.0;
        let info_w = (info_col.right() - info_x).max(0.0);
        let specs = self.specs.as_ref();
        let cpu_name = specs.map_or("Unknown CPU".to_string(), |s| ellipsize(&s.cpu, 34));
        ctx.text(
            &cpu_name,
            Rect::new(info_x, area.y + 8.0, info_w, 16.0),
            TextStyle::new(12.5, Weight::Semibold, theme::TEXT),
        );

        let core_line = match specs {
            Some(s) => {
                let mut parts = Vec::new();
                if let Some(generation) = s.generation.as_deref() {
                    parts.push(generation.to_string());
                }
                if s.cores > 0 {
                    parts.push(format!("{} cores", s.cores));
                }
                if s.threads > 0 {
                    parts.push(format!("{} threads", s.threads));
                }
                if s.mhz > 0 {
                    parts.push(format!("{:.2} GHz", s.mhz as f32 / 1000.0));
                }
                if parts.is_empty() {
                    "Cores / clock —".to_string()
                } else {
                    parts.join(" \u{00B7} ")
                }
            }
            None => "Cores / clock —".to_string(),
        };
        ctx.text(
            &core_line,
            Rect::new(info_x, area.y + 32.0, info_w, 14.0),
            TextStyle::new(11.0, Weight::Regular, theme::TEXT_DIM),
        );

        let gpu_line = match specs.and_then(|s| s.gpu.as_deref()) {
            Some(gpu) => format!("GPU  {}", ellipsize(gpu, 38)),
            None => "GPU  —".to_string(),
        };
        ctx.text(
            &gpu_line,
            Rect::new(info_x, area.y + 56.0, info_w, 14.0),
            TextStyle::new(11.0, Weight::Regular, theme::TEXT_DIM),
        );
    }

    fn card_accent(&self) -> Option<Color> {
        Some(CARD_ACCENT)
    }

    fn draw_card(&mut self, ctx: &mut DrawCtx, area: Rect) {
        ctx.text(
            "CPU",
            Rect::new(area.x, area.y + 4.0, 44.0, 16.0),
            TextStyle::new(11.0, Weight::Semibold, theme::TEXT_DIM),
        );
        let (cpu_text, cpu_col) = match self.cpu_pct {
            Some(p) => (format!("{:.0}%", p.clamp(0.0, 100.0)), theme::TEXT),
            None => ("—".to_string(), theme::TEXT_DIM),
        };
        ctx.text(
            &cpu_text,
            Rect::new(area.x + 36.0, area.y, (area.w - 36.0).max(0.0), 24.0),
            TextStyle::new(20.0, Weight::Bold, cpu_col).align(Align::Right),
        );

        let chart = Rect::new(area.x, area.y + 30.0, area.w, (area.h - 48.0).max(8.0));
        ctx.line(
            Point { x: chart.x, y: chart.bottom() },
            Point { x: chart.right(), y: chart.bottom() },
            theme::TEXT.with_alpha(0.18),
            1.0,
        );
        let count = self.len.min(CARD_SPARK);
        let start = self.len - count;
        if count == 1 {
            let y = chart.bottom() - (self.sample_at(start) / 100.0).clamp(0.0, 1.0) * chart.h;
            ctx.line(Point { x: chart.x, y }, Point { x: chart.right(), y }, theme::TEXT, 1.5);
        } else if count >= 2 {
            let step = chart.w / (CARD_SPARK - 1) as f32;
            let point_for = |i: usize| {
                let s = self.sample_at(start + i);
                Point {
                    x: chart.right() - (count - 1 - i) as f32 * step,
                    y: chart.bottom() - (s / 100.0).clamp(0.0, 1.0) * chart.h,
                }
            };
            let mut prev = point_for(0);
            for i in 1..count {
                let cur = point_for(i);
                ctx.line(prev, cur, theme::TEXT, 1.5);
                prev = cur;
            }
        }

        let ram_text = match self.ram {
            Some(r) => format!("RAM {:.0}%", r.percent.clamp(0.0, 100.0)),
            None => "RAM —".to_string(),
        };
        ctx.text(
            &ram_text,
            Rect::new(area.x, area.bottom() - 14.0, area.w, 14.0),
            TextStyle::new(11.0, Weight::Medium, theme::TEXT_DIM),
        );
    }
}

fn ellipsize(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn short_uptime(ms: u64) -> String {
    let total_min = ms / 60_000;
    let days = total_min / (60 * 24);
    let hours = (total_min / 60) % 24;
    let mins = total_min % 60;
    if days > 0 {
        format!("{days}d")
    } else if hours > 0 {
        format!("{hours}h")
    } else {
        format!("{mins}m")
    }
}

fn cpu_color(pct: f32) -> Color {
    if pct > 90.0 {
        theme::DANGER
    } else if pct > 70.0 {
        theme::WARN
    } else {
        theme::ACCENT
    }
}

fn disk_color(pct: f32) -> Color {
    if pct > 90.0 {
        theme::DANGER
    } else if pct > 80.0 {
        theme::WARN
    } else {
        Color::rgba(0.35, 0.85, 0.90, 1.0)
    }
}

/// One usage ring and its label, sized for the four-gauge row.
fn draw_gauge(
    ctx: &mut DrawCtx,
    center: Point,
    label: &str,
    value: Option<&str>,
    fraction: Option<f32>,
    color: Color,
    label_y: f32,
) {
    let radius = 19.0;
    let stroke = 4.5;
    ctx.stroke_circle(center, radius, color.with_alpha(0.18), stroke);
    if let Some(f) = fraction {
        ctx.arc(center, radius, f.clamp(0.0, 1.0), color, stroke);
    }
    let value_color = if value.is_some() { theme::TEXT } else { theme::TEXT_DIM };
    ctx.text(
        value.unwrap_or("—"),
        Rect::new(center.x - radius, center.y - 8.0, radius * 2.0, 16.0),
        TextStyle::new(12.0, Weight::Bold, value_color).align(Align::Center),
    );
    ctx.text(
        label,
        Rect::new(center.x - 32.0, label_y, 64.0, 12.0),
        TextStyle::new(10.5, Weight::Medium, theme::TEXT_DIM).align(Align::Center),
    );
}

fn filetime_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_cpu_times() -> Option<(u64, u64)> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    let idle_u = filetime_u64(idle);
    let total_u = filetime_u64(kernel).wrapping_add(filetime_u64(user));
    Some((idle_u, total_u))
}

fn read_ram() -> Option<RamStats> {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut mem) }.ok()?;
    if mem.ullTotalPhys == 0 {
        return None;
    }
    Some(RamStats {
        percent: mem.dwMemoryLoad.min(100) as f32,
    })
}

fn read_disk() -> Option<DiskStats> {
    let mut available = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            w!("C:\\"),
            Some(&mut available),
            Some(&mut total),
            Some(&mut free),
        )
        .ok()?;
    }
    let _ = available;
    if total == 0 {
        return None;
    }
    let used = total.saturating_sub(free);
    Some(DiskStats {
        percent: (used as f64 / total as f64 * 100.0) as f32,
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn reg_string(key: &str, value: &str) -> Option<String> {
    let key = wide(key);
    let value = wide(value);
    let mut buf = vec![0u16; 512];
    let mut bytes = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    let text: String = String::from_utf16_lossy(&buf[..len]);
    let text = text.trim_end_matches('\0').trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn reg_u32(key: &str, value: &str) -> Option<u32> {
    let key = wide(key);
    let value = wide(value);
    let mut out: u32 = 0;
    let mut bytes = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut out as *mut u32).cast()),
            Some(&mut bytes),
        )
        .is_ok()
    };
    ok.then_some(out)
}

fn read_specs() -> Option<Specs> {
    let raw = reg_string(CPU_KEY, "ProcessorNameString")?;
    let cpu = clean_cpu_name(&raw);
    let generation = cpu_generation(&raw);
    let (detected_cores, detected_threads) = read_cores_threads();
    let cores = reg_u32(CPU_KEY, "NumberOfCores").unwrap_or(detected_cores);
    let threads = reg_u32(CPU_KEY, "NumberOfLogicalProcessors").unwrap_or(detected_threads);
    // The name's "@ 1.90GHz" is the marketed clock; ~MHz is a live P-state.
    let mhz = parse_clock_mhz(&raw)
        .or_else(|| reg_u32(CPU_KEY, "~MHz"))
        .unwrap_or(0);
    Some(Specs { cpu, generation, cores, threads, mhz, gpu: read_gpu() })
}

/// Physical cores and logical processors. The registry only carries these on
/// some builds, so fall back to the kernel (cores via the topology query).
fn read_cores_threads() -> (u32, u32) {
    let threads = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    let mut len = 0u32;
    let _ = unsafe {
        GetLogicalProcessorInformation(None, &mut len)
    };
    let mut cores = 0u32;
    if len as usize >= std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>() {
        let count = len as usize / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        let mut entries = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); count];
        let mut bytes = len;
        if unsafe { GetLogicalProcessorInformation(Some(entries.as_mut_ptr()), &mut bytes) }.is_ok() {
            let n = bytes as usize / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
            cores = entries[..n]
                .iter()
                .filter(|e| e.Relationship == RelationProcessorCore)
                .count() as u32;
        }
    }
    (cores, threads)
}

fn parse_clock_mhz(raw: &str) -> Option<u32> {
    let idx = raw.find('@')?;
    let rest = raw[idx + 1..].trim_start();
    let number: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let ghz: f32 = number.parse().ok()?;
    (ghz > 0.2).then_some((ghz * 1000.0).round() as u32)
}

/// "Intel(R) Core(TM) i7-8665U CPU @ 1.90GHz" -> "Intel Core i7-8665U".
fn clean_cpu_name(raw: &str) -> String {
    let mut text = raw.replace("(R)", "").replace("(TM)", "");
    if let Some(idx) = text.find(" CPU") {
        text.truncate(idx);
    }
    if let Some(idx) = text.find('@') {
        text.truncate(idx);
    }
    text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        raw.trim().to_string()
    } else {
        text
    }
}

/// Model number -> marketing generation, e.g. i7-8665U -> "8th gen",
/// i7-12700 -> "12th gen". Only Intel naming is handled.
fn cpu_generation(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    for prefix in ["i3-", "i5-", "i7-", "i9-"] {
        let Some(idx) = lower.find(prefix) else { continue };
        let digits: String = lower[idx + prefix.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.len() < 4 {
            return None;
        }
        // 11xxx and up use two digits; older four-digit models use one.
        let gen = if digits.starts_with('1') {
            digits.get(..2)?.parse::<u32>().ok()?
        } else {
            digits.get(..1)?.parse::<u32>().ok()?
        };
        let suffix = match gen {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        };
        return Some(format!("{gen}{suffix} gen"));
    }
    None
}

fn read_gpu() -> Option<String> {
    for i in 0..8 {
        let key = format!("{GPU_CLASS_KEY}\\{i:04}");
        let Some(name) = reg_string(&key, "DriverDesc") else { continue };
        let lower = name.to_ascii_lowercase();
        if lower.contains("microsoft basic") || lower.contains("remote display") {
            continue;
        }
        return Some(name);
    }
    None
}

