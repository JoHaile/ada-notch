//! Placeholder; implemented in a follow-up task.

use crate::gfx::{DrawCtx, Rect};
use crate::pages::Page;
use crate::worker::Waker;

pub struct PrivacyPage;

impl PrivacyPage {
    pub fn new(_waker: Waker) -> Self {
        Self
    }
}

impl Page for PrivacyPage {
    fn title(&self) -> String {
        "Camera & mic".to_string()
    }

    fn draw(&mut self, _ctx: &mut DrawCtx, _area: Rect) {}
}
