//! Reminders page: timed reminders with natural-language entry (English + Turkish),
//! collapsed live activity, peek notifications, snooze and daily/weekday repeat.
//! Persisted in `reminders.txt` as tab-separated lines:
//! `YYYY-MM-DD HH:MM\t<none|daily|weekdays>\t<0|1>\t<text>`.

use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::gfx::{Align, Color, DrawCtx, Point, Rect, TextStyle, Weight};
use crate::pages::textfield::{Outcome, TextField};
use crate::pages::{Activity, Host, Mouse, Page};
use crate::store;
use crate::theme;
use crate::worker::{self, Peek, Waker};

const FILE: &str = "reminders.txt";
const TOP_H: f32 = 24.0;
const GAP: f32 = 4.0;
const ROW_H: f32 = 20.0;
const ADD_ICON_W: f32 = 26.0;
const SNOOZE_W: f32 = 36.0;
const DEL_W: f32 = 20.0;
const REPEAT_W: f32 = 16.0;
const CHECK_W: f32 = 14.0;

const SNOOZE_MINS: i64 = 10;
const ACTIVITY_WINDOW_MINS: i64 = 10;
const ACTIVITY_PRIORITY: u8 = 15;
const ACTIVITY_WIDTH: f32 = 210.0;
const PEEK_SECONDS: f32 = 8.0;
const ALARM_EMOJI: &str = "\u{23F0}";
const CARD_ACCENT: Color = Color::rgba(0.98, 0.72, 0.16, 1.0);

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

// ---------------------------------------------------------------- dates ----

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 (proleptic Gregorian, Howard Hinnant's algorithm).
fn to_days(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400) as i32 + i32::from(m <= 2);
    (y, m, d)
}

/// 0 = Monday ... 6 = Sunday (1970-01-01 was Thursday = 3).
fn weekday_mon0(days: i64) -> u32 {
    (days + 3).rem_euclid(7) as u32
}

/// Minutes since 1970-01-01 00:00 in local time.
fn from_parts(y: i32, m: u32, d: u32, hour: u32, min: u32) -> i64 {
    to_days(y, m, d) * 1440 + i64::from(hour) * 60 + i64::from(min)
}

fn day_of(mins: i64) -> i64 {
    mins.div_euclid(1440)
}

fn time_of_day(mins: i64) -> (u32, u32) {
    let m = mins.rem_euclid(1440) as u32;
    (m / 60, m % 60)
}

fn local_now_mins() -> i64 {
    let st = unsafe { GetLocalTime() };
    from_parts(
        i32::from(st.wYear),
        u32::from(st.wMonth),
        u32::from(st.wDay),
        u32::from(st.wHour),
        u32::from(st.wMinute),
    )
}

fn format_datetime(mins: i64) -> String {
    let (y, m, d) = from_days(day_of(mins));
    let (h, min) = time_of_day(mins);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}")
}

fn parse_datetime(s: &str) -> Option<i64> {
    let (date, time) = s.trim().split_once(' ')?;
    let mut parts = date.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=days_in_month(y, m)).contains(&d) {
        return None;
    }
    let (h, min) = parse_hhmm(time)?;
    Some(from_parts(y, m, d, h, min))
}

/// Human-friendly due label: "14:30", "Tomorrow 09:00", "Mon 09:00", or "Dec 05 09:00".
fn format_due(due: i64, now: i64) -> String {
    let d_due = day_of(due);
    let d_now = day_of(now);
    let (h, min) = time_of_day(due);
    let diff = d_due - d_now;
    if diff == 0 {
        format!("{h:02}:{min:02}")
    } else if diff == 1 {
        format!("Tomorrow {h:02}:{min:02}")
    } else if (2..=6).contains(&diff) {
        let wd = WEEKDAYS[weekday_mon0(d_due) as usize];
        format!("{wd} {h:02}:{min:02}")
    } else {
        let (_, m, d) = from_days(d_due);
        let mon = MONTHS[(m.clamp(1, 12) - 1) as usize];
        format!("{mon} {d:02} {h:02}:{min:02}")
    }
}

// ---------------------------------------------------------------- model ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repeat {
    None,
    Daily,
    Weekdays,
}

impl Repeat {
    fn code(self) -> &'static str {
        match self {
            Repeat::None => "none",
            Repeat::Daily => "daily",
            Repeat::Weekdays => "weekdays",
        }
    }

    fn from_code(code: &str) -> Option<Repeat> {
        match code {
            "none" => Some(Repeat::None),
            "daily" => Some(Repeat::Daily),
            "weekdays" => Some(Repeat::Weekdays),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Reminder {
    text: String,
    /// Local minutes since 1970-01-01 00:00.
    due: i64,
    repeat: Repeat,
    fired: bool,
}

fn parse_line(line: &str) -> Option<Reminder> {
    let mut parts = line.splitn(4, '\t');
    let due = parse_datetime(parts.next()?)?;
    let repeat = Repeat::from_code(parts.next()?)?;
    let fired = match parts.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let text = parts.next()?.trim();
    (!text.is_empty()).then(|| Reminder { text: text.to_string(), due, repeat, fired })
}

fn format_line(r: &Reminder) -> String {
    let clean: String = r
        .text
        .chars()
        .map(|c| if matches!(c, '\t' | '\r' | '\n') { ' ' } else { c })
        .collect();
    format!("{}\t{}\t{}\t{}", format_datetime(r.due), r.repeat.code(), u8::from(r.fired), clean.trim())
}

/// Finds a multi-word day phrase in `norm` (unused tokens): returns
/// `(start_index, word_count, days_from_today)`.
///
/// - `this weekend` / `this week` / `next week` (English + Turkish equivalents).
fn find_day_phrase(norm: &[String], used: &[bool], wd: u32) -> Option<(usize, usize, i64)> {
    let wd = wd as i64;
    // (first word, second word, days_from_today)
    let phrases: &[(&str, &str, i64)] = &[
        // This weekend: upcoming Saturday; on the weekend itself, today.
        ("this", "weekend", if wd >= 5 { 0 } else { 5 - wd }),
        ("this", "week", 6 - wd),                 // end of current week (Sunday)
        ("next", "week", 7 - wd),                 // Monday of next week
        ("bu", "hafta", 6 - wd),                  // Turkish: this week
        ("hafta", "sonu", if wd >= 5 { 0 } else { 5 - wd }), // Turkish: weekend
        ("gelecek", "hafta", 7 - wd),             // Turkish: next week
    ];
    for i in 0..norm.len().saturating_sub(1) {
        if used[i] || used[i + 1] {
            continue;
        }
        for (a, b, off) in phrases {
            if norm[i] == *a && norm[i + 1] == *b {
                return Some((i, 2, *off));
            }
        }
    }
    None
}

/// Finds an explicit `HH:MM` clock time anywhere in `s`.
fn find_clock(s: &str) -> Option<(u32, u32)> {
    s.split_whitespace().filter_map(|t| parse_hhmm(strip_punct(t))).next()
}

/// First occurrence of a repeating reminder strictly after `now`.
fn next_occurrence(mut due: i64, repeat: Repeat, now: i64) -> i64 {
    match repeat {
        Repeat::None => due,
        Repeat::Daily => {
            while due <= now {
                due += 1440;
            }
            due
        }
        Repeat::Weekdays => {
            while due <= now || weekday_mon0(day_of(due)) >= 5 {
                due += 1440;
            }
            due
        }
    }
}

// --------------------------------------------------------------- parser ----

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedReminder {
    text: String,
    due: i64,
    repeat: Repeat,
}

fn strip_punct(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | '!' | '?'))
}

/// Lowercases and folds Turkish diacritics to ASCII for forgiving keyword matching.
fn fold_tr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'I' | '\u{0131}' | '\u{0130}' => out.push('i'),
            '\u{011E}' | '\u{011F}' => out.push('g'),
            '\u{00DC}' | '\u{00FC}' => out.push('u'),
            '\u{015E}' | '\u{015F}' => out.push('s'),
            '\u{00D6}' | '\u{00F6}' => out.push('o'),
            '\u{00C7}' | '\u{00E7}' => out.push('c'),
            c => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    (h < 24 && m < 60).then_some((h, m))
}

fn parse_pos_int(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = s.parse().ok()?;
    (n > 0 && n <= 10_000).then_some(n)
}

fn parse_unit_word(s: &str, allow_short_en: bool) -> Option<i64> {
    match s {
        "m" if allow_short_en => Some(1),
        "h" if allow_short_en => Some(60),
        "min" | "mins" | "minute" | "minutes" | "dk" | "dakika" => Some(1),
        "hr" | "hrs" | "hour" | "hours" | "sa" | "saat" => Some(60),
        _ => None,
    }
}

fn parse_attached_duration(s: &str, allow_short_en: bool) -> Option<i64> {
    let split = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if split == 0 || split == s.len() {
        return None;
    }
    let n = parse_pos_int(&s[..split])?;
    let mult = parse_unit_word(&s[split..], allow_short_en)?;
    Some(n * mult)
}

/// Parses free-form reminder text (English + Turkish) into `(text, due, repeat)`.
/// Unrecognized or absent times default to `now + 60` (in 1 hour).
fn parse_reminder(input: &str, now: i64) -> Option<ParsedReminder> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let norm: Vec<String> = tokens.iter().map(|t| fold_tr(strip_punct(t))).collect();
    let mut used = vec![false; tokens.len()];

    // 1. Repeat keywords.
    let mut repeat = Repeat::None;
    let mut i = 0;
    while i < norm.len() {
        if repeat == Repeat::None && i + 1 < norm.len() {
            let pair = (norm[i].as_str(), norm[i + 1].as_str());
            if matches!(pair, ("her", "gun") | ("every", "day")) {
                repeat = Repeat::Daily;
                used[i] = true;
                used[i + 1] = true;
                i += 2;
                continue;
            }
            if pair == ("hafta", "ici") {
                repeat = Repeat::Weekdays;
                used[i] = true;
                used[i + 1] = true;
                i += 2;
                continue;
            }
        }
        if repeat == Repeat::None {
            match norm[i].as_str() {
                "daily" | "everyday" => {
                    repeat = Repeat::Daily;
                    used[i] = true;
                }
                "weekdays" | "weekday" => {
                    repeat = Repeat::Weekdays;
                    used[i] = true;
                    if i > 0 && !used[i - 1] && norm[i - 1] == "every" {
                        used[i - 1] = true;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    // 2. Relative durations ("in 10m", "in 2h", "1 hour after", "after 1 hour",
    //    "1 hour later", "10dk", "2 saat", "30 dakika sonra").
    let is_after = |w: &str| w == "sonra" || w == "after" || w == "later";
    let mut rel_mins: Option<i64> = None;
    for i in 0..norm.len() {
        if used[i] {
            continue;
        }
        // "after 1 hour" / "after 2 hours" / "later 1h".
        if (norm[i] == "in" || norm[i] == "after" || norm[i] == "later") && i + 1 < norm.len() && !used[i + 1] {
            if let Some(m) = parse_attached_duration(&norm[i + 1], true) {
                rel_mins = Some(m);
                used[i] = true;
                used[i + 1] = true;
                break;
            }
            if i + 2 < norm.len() && !used[i + 2] {
                if let (Some(n), Some(mult)) = (parse_pos_int(&norm[i + 1]), parse_unit_word(&norm[i + 2], true)) {
                    rel_mins = Some(n * mult);
                    used[i] = true;
                    used[i + 1] = true;
                    used[i + 2] = true;
                    if i + 3 < norm.len() && !used[i + 3] && is_after(&norm[i + 3]) {
                        used[i + 3] = true;
                    }
                    break;
                }
            }
        }
    }
    if rel_mins.is_none() {
        for i in 0..norm.len() {
            if used[i] {
                continue;
            }
            if let Some(m) = parse_attached_duration(&norm[i], false) {
                rel_mins = Some(m);
                used[i] = true;
                // trailing connector: "1h sonra", "1 hour after", "1 hour later".
                if i + 1 < norm.len() && !used[i + 1] && is_after(&norm[i + 1]) {
                    used[i + 1] = true;
                }
                break;
            }
            if i + 1 < norm.len() && !used[i + 1] {
                if let (Some(n), Some(mult)) = (parse_pos_int(&norm[i]), parse_unit_word(&norm[i + 1], false)) {
                    rel_mins = Some(n * mult);
                    used[i] = true;
                    used[i + 1] = true;
                    if i + 2 < norm.len() && !used[i + 2] && is_after(&norm[i + 2]) {
                        used[i + 2] = true;
                    }
                    break;
                }
            }
        }
    }

    // 3. Explicit day + clock time ("tomorrow 9:00", "yarın 9:00", "at 14:30", "14:30").
    let mut due: Option<i64> = rel_mins.map(|m| now + m);
    if due.is_none() {
        let today = day_of(now);
        let wd = weekday_mon0(today);
        let mut target_day: Option<i64> = None;
        // Consume a multi-word day phrase first so it doesn't shadow shorter words.
        if let Some((start, len, offset)) = find_day_phrase(&norm, &used, wd) {
            target_day = Some(today + offset);
            for k in 0..len {
                used[start + k] = true;
            }
        }
        for i in 0..norm.len() {
            if used[i] || target_day.is_some() {
                continue;
            }
            match norm[i].as_str() {
                "tomorrow" | "yarin" => {
                    target_day = Some(today + 1);
                    used[i] = true;
                    break;
                }
                "today" | "bugun" => {
                    target_day = Some(today);
                    used[i] = true;
                    break;
                }
                _ => {}
            }
        }
        let mut clock: Option<(u32, u32)> = None;
        for i in 0..norm.len() {
            if used[i] {
                continue;
            }
            if let Some(hm) = parse_hhmm(&norm[i]) {
                clock = Some(hm);
                used[i] = true;
                if i > 0 && !used[i - 1] && matches!(norm[i - 1].as_str(), "at" | "saat") {
                    used[i - 1] = true;
                }
                break;
            }
        }
        due = match (target_day, clock) {
            (Some(d), Some((h, m))) => Some(d * 1440 + i64::from(h) * 60 + i64::from(m)),
            (Some(d), None) => Some(d * 1440 + 9 * 60),
            (None, Some((h, m))) => {
                let candidate = today * 1440 + i64::from(h) * 60 + i64::from(m);
                Some(if candidate <= now { candidate + 1440 } else { candidate })
            }
            (None, None) => None,
        };
    }

    // 4. Bare short relative fallback ("10m", "2h") when no clock time was present.
    if due.is_none() {
        for i in 0..norm.len() {
            if used[i] {
                continue;
            }
            if let Some(m) = parse_attached_duration(&norm[i], true) {
                due = Some(now + m);
                rel_mins = Some(m);
                used[i] = true;
                break;
            }
        }
    }

    let mut due = due.unwrap_or(now + 60);
    if repeat == Repeat::Weekdays && rel_mins.is_none() {
        while weekday_mon0(day_of(due)) >= 5 {
            due += 1440;
        }
    }

    let kept: Vec<&str> = tokens
        .iter()
        .enumerate()
        .filter(|&(idx, _)| !used[idx])
        .map(|(_, &tok)| tok)
        .collect();
    let cleaned = kept
        .join(" ")
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .to_string();
    let text = if cleaned.is_empty() { "Reminder".to_string() } else { cleaned };

    Some(ParsedReminder { text, due, repeat })
}

// ---------------------------------------------------------------- layout ----

/// Quick-pick reminder timings offered as a time picker while adding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// Short reminders.
    OneHour,
    TwoHours,
    ThreeHours,
    /// Longer / mid-range reminders.
    Tomorrow,
    ThisWeekend,
    ThisWeek,
    NextWeek,
}

impl When {
    fn label(self) -> &'static str {
        match self {
            When::OneHour => "1 hour",
            When::TwoHours => "2 hours",
            When::ThreeHours => "3 hours",
            When::Tomorrow => "Tomorrow",
            When::ThisWeekend => "This weekend",
            When::ThisWeek => "This week",
            When::NextWeek => "Next week",
        }
    }

    /// Short = relative hours; long-mid = calendar days.
    fn is_short(self) -> bool {
        matches!(self, When::OneHour | When::TwoHours | When::ThreeHours)
    }

    /// Due time (local minutes since epoch) for `now`, honoring an optional
    /// clock time `(hour, minute)` typed by the user.
    fn due(self, now: i64, clock: Option<(u32, u32)>) -> i64 {
        let today = day_of(now);
        let wd = weekday_mon0(today) as i64;
        match self {
            When::OneHour => now + 60,
            When::TwoHours => now + 120,
            When::ThreeHours => now + 180,
            When::Tomorrow | When::ThisWeekend | When::ThisWeek | When::NextWeek => {
                let day = match self {
                    When::Tomorrow => today + 1,
                    When::ThisWeekend => today + if wd >= 5 { 0 } else { 5 - wd },
                    When::ThisWeek => today + (6 - wd),
                    When::NextWeek => today + (7 - wd),
                    _ => today,
                };
                let (h, m) = clock.unwrap_or((9, 0));
                day * 1440 + i64::from(h) * 60 + i64::from(m)
            }
        }
    }
}

/// Order shown in the picker.
const WHEN_SHORT: [When; 3] = [When::OneHour, When::TwoHours, When::ThreeHours];
const WHEN_LONG: [When; 4] = [When::Tomorrow, When::ThisWeekend, When::ThisWeek, When::NextWeek];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Add,
    Row(usize),
    Snooze(usize),
    Delete(usize),
    Pick(When),
}

impl Hit {
    fn row(self) -> Option<usize> {
        match self {
            Hit::Add | Hit::Pick(_) => None,
            Hit::Row(i) | Hit::Snooze(i) | Hit::Delete(i) => Some(i),
        }
    }
}

struct Layout {
    add: Rect,
    list: Rect,
    picker: Rect,
}

fn layout(area: Rect) -> Layout {
    let (add, rest) = area.split_top(TOP_H);
    let list = Rect::new(rest.x, rest.y + GAP, rest.w, (rest.h - GAP).max(0.0));
    Layout { add, list, picker: rest }
}

/// Pill rects for the time picker inside `pick`, plus a small hint line.
fn picker_rects(pick: Rect) -> Vec<(When, Rect)> {
    let gap = 3.0;
    let ph = 17.0;
    let mut out = Vec::new();
    // Row A: short reminders (3 pills).
    let n_short = WHEN_SHORT.len() as f32;
    let w_short = ((pick.w - gap * (n_short - 1.0)) / n_short).max(1.0);
    let a_y = pick.y + GAP;
    for (i, &when) in WHEN_SHORT.iter().enumerate() {
        let x = pick.x + i as f32 * (w_short + gap);
        out.push((when, Rect::new(x, a_y, w_short, ph)));
    }
    // Row B: long / mid reminders (4 pills).
    let n_long = WHEN_LONG.len() as f32;
    let w_long = ((pick.w - gap * (n_long - 1.0)) / n_long).max(1.0);
    let b_y = a_y + ph + gap;
    for (i, &when) in WHEN_LONG.iter().enumerate() {
        let x = pick.x + i as f32 * (w_long + gap);
        out.push((when, Rect::new(x, b_y, w_long, ph)));
    }
    out
}

/// Height of the time picker panel.
fn picker_height() -> f32 {
    GAP + 17.0 + GAP + 17.0 + GAP + 12.0
}

// ------------------------------------------------------------------ page ----

pub struct RemindersPage {
    waker: Waker,
    reminders: Vec<Reminder>,
    scroll: f32,
    list_h: f32,
    hover: Option<Hit>,
    field: TextField,
    last_minute: i64,
}

impl RemindersPage {
    pub fn new(waker: Waker) -> Self {
        let now = local_now_mins();
        let today = day_of(now);
        let raw: Vec<Reminder> = store::read_lines(FILE).iter().filter_map(|l| parse_line(l)).collect();
        let before = raw.len();
        let mut reminders: Vec<Reminder> = raw
            .into_iter()
            .filter(|r| !(r.fired && r.repeat == Repeat::None && day_of(r.due) < today))
            .collect();
        Self::sort_list(&mut reminders);
        let page = Self {
            waker,
            reminders,
            scroll: 0.0,
            list_h: ROW_H * 3.0,
            hover: None,
            field: TextField::default(),
            last_minute: now,
        };
        if page.reminders.len() != before {
            page.save();
        }
        page
    }

    fn sort_list(list: &mut [Reminder]) {
        list.sort_by_key(|r| (r.fired, r.due));
    }

    fn save(&self) {
        let lines: Vec<String> = self.reminders.iter().map(format_line).collect();
        let _ = store::write_lines(FILE, &lines);
    }

    fn next_upcoming(&self, now: i64) -> Option<&Reminder> {
        self.reminders
            .iter()
            .filter(|r| !r.fired && r.due <= now + ACTIVITY_WINDOW_MINS)
            .min_by_key(|r| r.due)
    }

    fn max_scroll(&self) -> f32 {
        (self.reminders.len() as f32 * ROW_H - self.list_h).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
    }

    fn ensure_visible(&mut self, i: usize) {
        let top = i as f32 * ROW_H;
        if top < self.scroll {
            self.scroll = top;
        } else if top + ROW_H > self.scroll + self.list_h {
            self.scroll = top + ROW_H - self.list_h;
        }
        self.clamp_scroll();
    }

    fn row_rect(list: Rect, i: usize, scroll: f32) -> Rect {
        Rect::new(list.x, list.y + i as f32 * ROW_H - scroll, list.w, ROW_H)
    }

    fn row_buttons(row: Rect) -> (Rect, Rect) {
        let del = Rect::new(row.right() - DEL_W, row.y, DEL_W, ROW_H);
        let snooze = Rect::new(del.x - SNOOZE_W - 2.0, row.y, SNOOZE_W, ROW_H);
        (snooze, del)
    }

    fn hit(&self, p: Point, area: Rect) -> Option<Hit> {
        let lay = layout(area);
        if lay.add.contains(p) {
            return Some(Hit::Add);
        }
        // While editing, a time picker replaces the list.
        if self.field.is_active() {
            for (when, r) in picker_rects(lay.picker) {
                if r.contains(p) {
                    return Some(Hit::Pick(when));
                }
            }
            return None;
        }
        if !lay.list.contains(p) {
            return None;
        }
        let i = ((p.y - lay.list.y + self.scroll) / ROW_H).floor();
        if i < 0.0 || i as usize >= self.reminders.len() {
            return None;
        }
        let i = i as usize;
        let row = Self::row_rect(lay.list, i, self.scroll);
        let (snooze, del) = Self::row_buttons(row);
        Some(if del.contains(p) {
            Hit::Delete(i)
        } else if snooze.contains(p) {
            Hit::Snooze(i)
        } else {
            Hit::Row(i)
        })
    }

    fn begin_edit(&mut self, host: &mut Host) {
        self.field.begin("");
        host.want_keyboard = true;
    }

    fn finish_edit(&mut self, commit: bool) {
        let raw = self.field.finish();
        if !commit {
            return;
        }
        let now = local_now_mins();
        let Some(parsed) = parse_reminder(&raw, now) else { return };
        self.push_reminder(parsed.text, parsed.due, parsed.repeat, now);
    }

    /// A time-picker pill was clicked: add a reminder for `when`, keeping any
    /// text typed so far and any explicit clock time (e.g. "9:00") it contains.
    fn apply_when(&mut self, when: When) {
        let raw = self.field.finish();
        let now = local_now_mins();
        let (text, repeat) = match parse_reminder(&raw, now) {
            Some(p) => (p.text, p.repeat),
            None => ("Reminder".to_string(), Repeat::None),
        };
        let clock = find_clock(&raw);
        let due = when.due(now, clock);
        self.push_reminder(text, due, repeat, now);
    }

    fn push_reminder(&mut self, text: String, due: i64, repeat: Repeat, now: i64) {
        let was_active = self.next_upcoming(now).is_some();
        let added = Reminder { text, due, repeat, fired: false };
        let target_due = added.due;
        let target_text = added.text.clone();
        self.reminders.push(added);
        Self::sort_list(&mut self.reminders);
        if let Some(pos) = self.reminders.iter().position(|r| !r.fired && r.due == target_due && r.text == target_text) {
            self.ensure_visible(pos);
        }
        self.save();
        if self.next_upcoming(now).is_some() != was_active {
            self.waker.wake();
        }
    }

    fn snooze(&mut self, i: usize) {
        let now = local_now_mins();
        let was_active = self.next_upcoming(now).is_some();
        let Some(r) = self.reminders.get_mut(i) else { return };
        r.due = now + SNOOZE_MINS;
        r.fired = false;
        Self::sort_list(&mut self.reminders);
        self.save();
        if self.next_upcoming(now).is_some() != was_active {
            self.waker.wake();
        }
    }

    fn remove(&mut self, i: usize) {
        if i >= self.reminders.len() {
            return;
        }
        let now = local_now_mins();
        let was_active = self.next_upcoming(now).is_some();
        self.reminders.remove(i);
        self.clamp_scroll();
        self.save();
        if self.next_upcoming(now).is_some() != was_active {
            self.waker.wake();
        }
    }

    fn press(&mut self, p: Point, area: Rect, host: &mut Host) -> bool {
        match self.hit(p, area) {
            Some(Hit::Add) if !self.field.is_active() => self.begin_edit(host),
            Some(Hit::Pick(when)) => {
                self.apply_when(when);
                self.hover = self.hit(p, area);
            }
            Some(Hit::Snooze(i)) => {
                self.snooze(i);
                self.hover = self.hit(p, area);
            }
            Some(Hit::Delete(i)) => {
                self.remove(i);
                self.hover = self.hit(p, area);
            }
            _ => return false,
        }
        true
    }

    /// Compact time picker shown under the add field while editing.
    fn draw_picker(&self, ctx: &mut DrawCtx, pick: Rect) {
        ctx.push_clip(pick);
        let pill_style = |color| TextStyle::new(10.5, Weight::Medium, color).align(Align::Center);
        for (when, r) in picker_rects(pick) {
            let hovered = self.hover == Some(Hit::Pick(when));
            ctx.fill_rect(r, 6.0, if hovered { theme::CARD_HOVER } else { theme::CARD });
            if hovered {
                ctx.stroke_rect(r, 6.0, theme::ACCENT, 1.0, false);
            }
            let color = if hovered { theme::ACCENT } else { theme::TEXT_DIM };
            // Short reminders accented differently from long / mid ones.
            let color = if when.is_short() && !hovered { theme::TEXT } else { color };
            ctx.text(when.label(), r, pill_style(color));
        }
        // Hint: explicit typed times also work.
        let hint_y = pick.y + picker_height() - 12.0;
        if pick.bottom() - hint_y >= 10.0 {
            ctx.text(
                "or type: 1 hour \u{00B7} 2 hours \u{00B7} 3 hours \u{00B7} 1 hour after \u{00B7} 09:00 \u{00B7} tomorrow 9:00",
                Rect::new(pick.x, hint_y, pick.w, 12.0),
                TextStyle::new(9.0, Weight::Regular, theme::TEXT_FAINT),
            );
        }
        ctx.pop_clip();
    }
}

impl Page for RemindersPage {
    fn title(&self) -> String {
        "Reminders".to_string()
    }

    fn tick(&mut self) -> bool {
        let mut redraw = self.field.blink();
        let now = local_now_mins();
        let mut dirty = false;

        if now != self.last_minute {
            if day_of(now) != day_of(self.last_minute) {
                let today = day_of(now);
                let before = self.reminders.len();
                self.reminders
                    .retain(|r| !(r.fired && r.repeat == Repeat::None && day_of(r.due) < today));
                if self.reminders.len() != before {
                    self.clamp_scroll();
                    dirty = true;
                }
            }
            self.last_minute = now;
            redraw = true;
        }

        let mut fired_any = false;
        for r in &mut self.reminders {
            if !r.fired && r.due <= now {
                worker::peek(Peek {
                    icon: ALARM_EMOJI.into(),
                    emoji: true,
                    accent: theme::WARN,
                    title: "Reminder".into(),
                    body: r.text.clone(),
                    seconds: PEEK_SECONDS,
                    action: None,
                });
                if r.repeat == Repeat::None {
                    r.fired = true;
                } else {
                    r.due = next_occurrence(r.due, r.repeat, now);
                    r.fired = false;
                }
                fired_any = true;
                dirty = true;
            }
        }

        if fired_any {
            Self::sort_list(&mut self.reminders);
            redraw = true;
        }
        if dirty {
            self.save();
        }
        redraw
    }

    fn draw(&mut self, ctx: &mut DrawCtx, area: Rect) {
        let lay = layout(area);
        self.list_h = lay.list.h;
        self.clamp_scroll();

        // Add field.
        let editing = self.field.is_active();
        let hover_add = self.hover == Some(Hit::Add) && !editing;
        ctx.fill_rect(lay.add, 12.0, if hover_add { theme::CARD_HOVER } else { theme::CARD });
        if editing {
            ctx.stroke_rect(lay.add, 12.0, theme::BORDER, 1.0, false);
        }
        let (icon, field) = lay.add.split_left(ADD_ICON_W);
        ctx.text("\u{E710}", icon, TextStyle::icon(11.0, theme::TEXT_DIM));
        let field = Rect::new(field.x, field.y, (field.w - 8.0).max(0.0), field.h);
        if editing {
            self.field.draw(
                ctx,
                field,
                TextStyle::new(12.0, Weight::Regular, theme::TEXT),
                "Remind me to\u{2026}",
            );
        } else {
            ctx.text(
                "Remind me to\u{2026}",
                field,
                TextStyle::new(12.0, Weight::Medium, theme::TEXT_DIM),
            );
        }

        // Time picker replaces the list while adding.
        if editing {
            self.draw_picker(ctx, lay.picker);
            return;
        }

        // Empty state.
        if self.reminders.is_empty() {
            ctx.text(
                "Try: \"call mom at 18:00\"",
                lay.list,
                TextStyle::new(12.0, Weight::Regular, theme::TEXT_DIM).align(Align::Center),
            );
            return;
        }

        // Reminder list.
        let now = local_now_mins();
        ctx.push_clip(lay.list);
        let first = (self.scroll / ROW_H).floor().max(0.0) as usize;
        let hovered_row = self.hover.and_then(Hit::row);
        for i in first..self.reminders.len() {
            let row = Self::row_rect(lay.list, i, self.scroll);
            if row.y >= lay.list.bottom() {
                break;
            }
            let hovered = hovered_row == Some(i);
            if hovered {
                ctx.fill_rect(row, 6.0, theme::CARD);
            }
            let rem = &self.reminders[i];
            let mut left_x = row.x + 6.0;

            if rem.fired {
                ctx.text(
                    "\u{E73E}",
                    Rect::new(left_x, row.y, CHECK_W, ROW_H),
                    TextStyle::icon(9.5, theme::TEXT_FAINT),
                );
                left_x += CHECK_W + 2.0;
            }

            let due_str = format_due(rem.due, now);
            let due_color = if rem.fired { theme::TEXT_FAINT } else { theme::ACCENT };
            let due_style = TextStyle::new(11.0, Weight::Semibold, due_color);
            let due_w = ctx.measure_text(&due_str, &due_style) + 2.0;
            ctx.text(&due_str, Rect::new(left_x, row.y, due_w, ROW_H), due_style);
            left_x += due_w + 6.0;

            let (snooze_rect, del_rect) = Self::row_buttons(row);
            let mut right_x = if hovered { snooze_rect.x - 4.0 } else { row.right() - 6.0 };

            if rem.repeat != Repeat::None && right_x - left_x >= REPEAT_W {
                let rep_rect = Rect::new(right_x - REPEAT_W, row.y, REPEAT_W, ROW_H);
                let rep_color = if rem.fired { theme::TEXT_FAINT } else { theme::TEXT_DIM };
                ctx.text("\u{E8EE}", rep_rect, TextStyle::icon(10.0, rep_color));
                right_x = rep_rect.x - 4.0;
            }

            let text_w = (right_x - left_x).max(0.0);
            if text_w > 8.0 {
                let text_rect = Rect::new(left_x, row.y, text_w, ROW_H);
                let text_color = if rem.fired { theme::TEXT_FAINT } else { theme::TEXT };
                let text_style = TextStyle::new(12.0, Weight::Regular, text_color);
                ctx.text(&rem.text, text_rect, text_style);
                if rem.fired {
                    let w = ctx.measure_text(&rem.text, &text_style).min(text_rect.w);
                    let y = row.y + ROW_H / 2.0;
                    ctx.line(
                        Point { x: text_rect.x, y },
                        Point { x: text_rect.x + w, y },
                        theme::TEXT_FAINT,
                        1.0,
                    );
                }
            }

            if hovered {
                let snooze_hover = self.hover == Some(Hit::Snooze(i));
                let pill = snooze_rect.inset(0.0, 2.0);
                ctx.fill_rect(pill, 5.0, if snooze_hover { theme::CARD_HOVER } else { theme::CARD });
                let snooze_color = if snooze_hover { theme::ACCENT } else { theme::TEXT_DIM };
                ctx.text(
                    "+10m",
                    pill,
                    TextStyle::new(10.0, Weight::Medium, snooze_color).align(Align::Center),
                );

                let del_color = if self.hover == Some(Hit::Delete(i)) { theme::DANGER } else { theme::TEXT_DIM };
                ctx.text("\u{E711}", del_rect, TextStyle::icon(9.0, del_color));
            }
        }
        ctx.pop_clip();
    }

    fn on_mouse(&mut self, ev: Mouse, area: Rect, host: &mut Host) -> bool {
        self.list_h = layout(area).list.h;
        match ev {
            Mouse::Move(p) => {
                let hit = self.hit(p, area);
                let changed = hit != self.hover;
                self.hover = hit;
                changed
            }
            Mouse::Leave => self.hover.take().is_some(),
            Mouse::Down(p) | Mouse::DoubleClick(p) => self.press(p, area, host),
            Mouse::Wheel(p, delta) => {
                if !area.contains(p) {
                    return false;
                }
                let before = self.scroll;
                self.scroll -= delta * ROW_H;
                self.clamp_scroll();
                self.hover = self.hit(p, area);
                self.scroll != before
            }
            Mouse::Up(_) => false,
        }
    }

    fn on_char(&mut self, ch: char) -> bool {
        self.field.insert(ch)
    }

    fn on_key(&mut self, vk: u16) -> bool {
        if !self.field.is_active() {
            return false;
        }
        match self.field.key(vk) {
            Outcome::Commit => self.finish_edit(true),
            Outcome::Cancel => self.finish_edit(false),
            Outcome::Pending => {}
        }
        true
    }

    fn editing(&self) -> bool {
        self.field.is_active()
    }

    fn on_focus_lost(&mut self) -> bool {
        if !self.field.is_active() {
            return false;
        }
        self.finish_edit(true);
        true
    }

    fn activity(&self) -> Option<Activity> {
        let now = local_now_mins();
        self.next_upcoming(now)
            .map(|_| Activity { priority: ACTIVITY_PRIORITY, width: ACTIVITY_WIDTH })
    }

    fn draw_activity(&mut self, ctx: &mut DrawCtx, notch: Rect) {
        let now = local_now_mins();
        let Some(rem) = self.next_upcoming(now) else { return };
        let diff = (rem.due - now).max(0);
        let when = if diff == 0 { "now".to_string() } else { format!("in {diff} min") };

        let bell_rect = Rect::new(notch.x + 10.0, notch.y, 16.0, notch.h);
        ctx.text("\u{EA8F}", bell_rect, TextStyle::icon(12.0, theme::WARN));

        let when_style = TextStyle::new(11.5, Weight::Semibold, theme::WARN);
        let when_w = ctx.measure_text(&when, &when_style) + 2.0;
        let when_x = bell_rect.right() + 4.0;
        ctx.text(&when, Rect::new(when_x, notch.y, when_w, notch.h), when_style);

        let text_x = when_x + when_w + 6.0;
        let text_w = (notch.right() - 12.0 - text_x).max(0.0);
        if text_w > 12.0 {
            ctx.text(
                &rem.text,
                Rect::new(text_x, notch.y, text_w, notch.h),
                TextStyle::new(11.5, Weight::Medium, theme::TEXT),
            );
        }
    }

    fn card_accent(&self) -> Option<Color> {
        Some(CARD_ACCENT)
    }

    fn draw_card(&mut self, ctx: &mut DrawCtx, area: Rect) {
        ctx.push_clip(area);
        let (header, rest) = area.split_top(18.0);
        ctx.text("\u{EA8F}", Rect::new(header.x, header.y, 15.0, header.h), TextStyle::icon(12.0, theme::TEXT));
        let title_x = header.x + 18.0;
        ctx.text(
            "Reminders",
            Rect::new(title_x, header.y, (header.right() - title_x).max(0.0), header.h),
            TextStyle::new(12.5, Weight::Bold, theme::TEXT),
        );

        let now = local_now_mins();
        if let Some(rem) = self.reminders.iter().filter(|r| !r.fired).min_by_key(|r| r.due) {
            let due_str = format_due(rem.due, now);
            let time_rect = Rect::new(rest.x, rest.y + 8.0, rest.w, 24.0);
            ctx.text(&due_str, time_rect, TextStyle::new(18.0, Weight::Bold, theme::TEXT));

            let text_rect = Rect::new(rest.x, rest.y + 34.0, rest.w, 18.0);
            ctx.text(&rem.text, text_rect, TextStyle::new(11.5, Weight::Medium, theme::TEXT_DIM));
        } else {
            ctx.text(
                "Nothing scheduled",
                rest,
                TextStyle::new(12.0, Weight::Medium, theme::TEXT_DIM).align(Align::Center),
            );
        }
        ctx.pop_clip();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday 2026-11-18 10:00.
    fn fixed_now() -> i64 {
        from_parts(2026, 11, 18, 10, 0)
    }

    #[test]
    fn relative_english_and_turkish() {
        let now = fixed_now();
        assert_eq!(
            parse_reminder("check oven in 10m", now),
            Some(ParsedReminder { text: "check oven".into(), due: now + 10, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("stretch in 2h", now),
            Some(ParsedReminder { text: "stretch".into(), due: now + 120, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("tea 10dk", now),
            Some(ParsedReminder { text: "tea".into(), due: now + 10, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("drink water 2 saat", now),
            Some(ParsedReminder { text: "drink water".into(), due: now + 120, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("su i\u{00E7} 15 dk sonra", now),
            Some(ParsedReminder { text: "su i\u{00E7}".into(), due: now + 15, repeat: Repeat::None })
        );
    }

    #[test]
    fn clock_time_today_and_past_rolls_to_tomorrow() {
        let now = fixed_now();
        assert_eq!(
            parse_reminder("call mom at 14:30", now),
            Some(ParsedReminder {
                text: "call mom".into(),
                due: from_parts(2026, 11, 18, 14, 30),
                repeat: Repeat::None,
            })
        );
        assert_eq!(
            parse_reminder("standup 09:00", now),
            Some(ParsedReminder {
                text: "standup".into(),
                due: from_parts(2026, 11, 19, 9, 0),
                repeat: Repeat::None,
            })
        );
    }

    #[test]
    fn tomorrow_english_and_turkish() {
        let now = fixed_now();
        assert_eq!(
            parse_reminder("dentist tomorrow 9:00", now),
            Some(ParsedReminder {
                text: "dentist".into(),
                due: from_parts(2026, 11, 19, 9, 0),
                repeat: Repeat::None,
            })
        );
        assert_eq!(
            parse_reminder("doktor yar\u{0131}n 9:00", now),
            Some(ParsedReminder {
                text: "doktor".into(),
                due: from_parts(2026, 11, 19, 9, 0),
                repeat: Repeat::None,
            })
        );
    }

    #[test]
    fn repeat_suffixes_and_default_time() {
        let now = fixed_now();
        assert_eq!(
            parse_reminder("take pills 08:30 daily", now),
            Some(ParsedReminder {
                text: "take pills".into(),
                due: from_parts(2026, 11, 19, 8, 30),
                repeat: Repeat::Daily,
            })
        );
        assert_eq!(
            parse_reminder("vitamin 20:00 her g\u{00FC}n", now),
            Some(ParsedReminder {
                text: "vitamin".into(),
                due: from_parts(2026, 11, 18, 20, 0),
                repeat: Repeat::Daily,
            })
        );
        assert_eq!(
            parse_reminder("standup 10:30 weekdays", now),
            Some(ParsedReminder {
                text: "standup".into(),
                due: from_parts(2026, 11, 18, 10, 30),
                repeat: Repeat::Weekdays,
            })
        );
        assert_eq!(
            parse_reminder("toplant\u{0131} 11:00 hafta i\u{00E7}i", now),
            Some(ParsedReminder {
                text: "toplant\u{0131}".into(),
                due: from_parts(2026, 11, 18, 11, 0),
                repeat: Repeat::Weekdays,
            })
        );
        assert_eq!(
            parse_reminder("buy milk", now),
            Some(ParsedReminder { text: "buy milk".into(), due: now + 60, repeat: Repeat::None })
        );
        assert_eq!(parse_reminder("   ", now), None);
    }

    #[test]
    fn date_math_and_weekday_rollover() {
        // Friday 2026-11-20 09:00 -> Monday 2026-11-23 09:00.
        let fri = from_parts(2026, 11, 20, 9, 0);
        assert_eq!(weekday_mon0(day_of(fri)), 4);
        assert_eq!(next_occurrence(fri, Repeat::Weekdays, fri), from_parts(2026, 11, 23, 9, 0));
        assert_eq!(from_days(to_days(2026, 11, 28)), (2026, 11, 28));
        assert_eq!(format_due(from_parts(2026, 11, 23, 9, 0), fixed_now()), "Mon 09:00");
    }

    #[test]
    fn hour_relative_with_after_and_later() {
        let now = fixed_now();
        assert_eq!(
            parse_reminder("call in 1 hour after", now),
            Some(ParsedReminder { text: "call".into(), due: now + 60, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("call 1 hour after", now),
            Some(ParsedReminder { text: "call".into(), due: now + 60, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("call after 2 hours", now),
            Some(ParsedReminder { text: "call".into(), due: now + 120, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("call 3 hours", now),
            Some(ParsedReminder { text: "call".into(), due: now + 180, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("call 3 hour", now),
            Some(ParsedReminder { text: "call".into(), due: now + 180, repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("call 1 hour later", now),
            Some(ParsedReminder { text: "call".into(), due: now + 60, repeat: Repeat::None })
        );
    }

    #[test]
    fn named_days_weekend_week_next_week() {
        // fixed_now = Wednesday 2026-11-18 10:00.
        let now = fixed_now();
        let at9 = |y, m, d| from_parts(y, m, d, 9, 0);
        // This weekend -> upcoming Saturday 2026-11-21 09:00.
        assert_eq!(
            parse_reminder("party this weekend", now),
            Some(ParsedReminder { text: "party".into(), due: at9(2026, 11, 21), repeat: Repeat::None })
        );
        // This week -> Sunday 2026-11-22 09:00.
        assert_eq!(
            parse_reminder("party this week", now),
            Some(ParsedReminder { text: "party".into(), due: at9(2026, 11, 22), repeat: Repeat::None })
        );
        // Next week -> Monday 2026-11-23 09:00.
        assert_eq!(
            parse_reminder("party next week", now),
            Some(ParsedReminder { text: "party".into(), due: at9(2026, 11, 23), repeat: Repeat::None })
        );
        // Explicit clock time combines with a named day.
        assert_eq!(
            parse_reminder("party this weekend at 18:00", now),
            Some(ParsedReminder { text: "party".into(), due: from_parts(2026, 11, 21, 18, 0), repeat: Repeat::None })
        );
        assert_eq!(
            parse_reminder("party next week 14:30", now),
            Some(ParsedReminder { text: "party".into(), due: from_parts(2026, 11, 23, 14, 30), repeat: Repeat::None })
        );
    }

    #[test]
    fn when_picker_due_times() {
        // Wednesday 2026-11-18 10:00.
        let now = fixed_now();
        assert_eq!(When::OneHour.due(now, None), now + 60);
        assert_eq!(When::TwoHours.due(now, None), now + 120);
        assert_eq!(When::ThreeHours.due(now, None), now + 180);
        assert_eq!(When::Tomorrow.due(now, None), from_parts(2026, 11, 19, 9, 0));
        assert_eq!(When::ThisWeekend.due(now, None), from_parts(2026, 11, 21, 9, 0));
        assert_eq!(When::ThisWeek.due(now, None), from_parts(2026, 11, 22, 9, 0));
        assert_eq!(When::NextWeek.due(now, None), from_parts(2026, 11, 23, 9, 0));
        // A typed clock time is honored for the calendar presets.
        assert_eq!(When::Tomorrow.due(now, Some((14, 30))), from_parts(2026, 11, 19, 14, 30));
        assert_eq!(When::NextWeek.due(now, Some((8, 15))), from_parts(2026, 11, 23, 8, 15));
    }

    #[test]
    fn find_clock_scans_tokens() {
        assert_eq!(find_clock("pay bill at 9:00"), Some((9, 0)));
        assert_eq!(find_clock("meeting 14:30 tomorrow"), Some((14, 30)));
        assert_eq!(find_clock("1 hour after"), None);
        assert_eq!(find_clock("call mom"), None);
    }

    #[test]
    fn persistence_roundtrip_and_bad_lines() {
        let r = Reminder {
            text: "call mom".into(),
            due: from_parts(2026, 11, 18, 18, 0),
            repeat: Repeat::Daily,
            fired: false,
        };
        assert_eq!(parse_line(&format_line(&r)), Some(r));
        assert_eq!(parse_line("corrupt line"), None);
        assert_eq!(parse_line("2026-13-99 10:00\tnone\t0\tbad date"), None);
        assert_eq!(parse_line("2026-11-18 18:00\tweekly\t0\tbad repeat"), None);
        assert_eq!(parse_line("2026-11-18 18:00\tnone\t0\t   "), None);
    }
}
