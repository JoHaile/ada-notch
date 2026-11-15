//! Placeholder; implemented in a follow-up task.

use crate::gfx::{DrawCtx, Rect};
use crate::pages::Page;
use crate::worker::Waker;

pub struct GamesPage;

impl GamesPage {
    pub fn new(_waker: Waker) -> Self {
        Self
    }
}

impl Page for GamesPage {
    fn title(&self) -> String {
        "Games".to_string()
    }

    fn draw(&mut self, _ctx: &mut DrawCtx, _area: Rect) {}
}
