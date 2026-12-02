//! Ada's notch geometry, springs and chrome sizes, on top of the shared colors
//! from `ada_core::theme` (re-exported so `theme::TEXT` etc. keep working).

use ada_core::gfx::{Color, Rect};

pub use ada_core::theme::notch::COLLAPSED_H;
pub use ada_core::theme::*;

pub const COLLAPSED_W: f32 = 150.0;
pub const EXPANDED_W: f32 = 420.0;
pub const EXPANDED_H: f32 = 140.0;
/// Height of the expanded panel while the Controls panel is open.
pub const CONTROL_H: f32 = 204.0;
/// Width of the expanded panel while the Controls panel is open: the six
/// tiles and their labels need more room than a normal page.
pub const CONTROL_W: f32 = 560.0;
/// Height of the expanded panel on the Notifications page, so the list shows
/// several toasts instead of two cramped rows.
pub const NOTIFICATIONS_H: f32 = 320.0;
/// Width of the expanded panel while the Overview page (cards) is shown.
pub const OVERVIEW_W: f32 = 680.0;
/// Width of the System page: the CPU/disk/spec dashboard needs three columns.
pub const SYSTEM_W: f32 = 660.0;
/// Width of the Football page: hero match + five-row Next 5 / Last 5 lists.
pub const FOOTBALL_W: f32 = 560.0;
/// Height of the Football page: header + hero + tab switch + five match rows.
pub const FOOTBALL_H: f32 = 316.0;
/// Overview layout: side inset of the card row, gap between cards, corner radius.
pub const CARD_INSET: f32 = 14.0;
pub const CARD_GAP: f32 = 8.0;
pub const CARD_RADIUS: f32 = 14.0;
/// "Minimal notch" setting: a small, empty pill.
pub const MINIMAL_W: f32 = 104.0;
pub const MINIMAL_H: f32 = 24.0;
/// Height of the Overview's look picker (background styles + notch size).
pub const PICKER_H: f32 = 224.0;
/// Size while showing a peek (notification, timer finished, ...).
pub const PEEK_W: f32 = 360.0;
pub const PEEK_H: f32 = 64.0;
/// Size while celebrating a charger being plugged in: bigger than the idle
/// pill, but far from the expanded panel.
pub const CHARGE_W: f32 = 224.0;
pub const CHARGE_H: f32 = 52.0;
/// Apple-style green used for the charging battery and its celebration.
pub const CHARGE_GREEN: Color = Color::rgba(0.188, 0.820, 0.345, 1.0);
/// Bottom corner radius = BASE + GROWTH * expansion (clamped to half the size).
pub const BOTTOM_RADIUS_BASE: f32 = 14.0;
pub const BOTTOM_RADIUS_GROWTH: f32 = 18.0;
/// Concave top "ear" radius = BASE + GROWTH * expansion.
pub const EAR_RADIUS_BASE: f32 = 10.0;
pub const EAR_RADIUS_GROWTH: f32 = 12.0;
/// Size springs (stiffness 260, damping 32 - critically damped, snappy open /
/// close with no visible bounce; matches a native spring feel).
pub const SIZE_STIFFNESS: f32 = 260.0;
pub const SIZE_DAMPING: f32 = 32.0;
/// Horizontal slide distance when switching pages.
pub const PAGE_SLIDE: f32 = 60.0;

/// Window size: room for the ears and spring overshoot. The notch's size
/// setting scales both, and `place_window` resizes the native window to match.
pub const WINDOW_W: f32 = 780.0;
pub const WINDOW_H: f32 = 380.0;

pub const HEADER_H: f32 = 30.0;
/// Page content area, relative to the expanded panel's top-left corner.
pub const BODY: Rect = Rect { x: 38.0, y: 32.0, w: EXPANDED_W - 76.0, h: BODY_H };
/// Space kept below the page body for the page icons.
pub const BODY_MARGIN_B: f32 = 20.0;
pub const ARROW_RADIUS: f32 = 9.0;
pub const ARROW_INSET: f32 = 18.0;
/// Page navigation dock at the bottom of the expanded panel.
pub const ICON_SLOT: f32 = 24.0;
pub const ICON_BOX: f32 = 18.0;
pub const ICON_SIZE: f32 = 12.5;
pub const ICON_SIZE_IDLE: f32 = 11.0;
/// Height of the floating dock capsule behind the page icons.
pub const DOCK_H: f32 = 18.0;
/// Extra room around the icons inside the dock capsule.
pub const DOCK_PAD: f32 = 7.0;
