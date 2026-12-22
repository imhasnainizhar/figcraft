//! What the page shows of a kept document: where saving it stands, in the window's top corner, and
//! before it is open, why not.

use egui::{Align2, Area, Id, Order, RichText};

use super::{Opening, SaveState};
use crate::i18n::tr;
use crate::theme::{Tokens, regular};

/// How far the save state's end is from the window's edge: it stands in the tab strip, clear of the
/// notifications and theme buttons there.
const CORNER_ROOM: f32 = 88.0;

/// Show `state` in the tab strip's end; screen readers hear each change.
pub fn save_state_badge(ctx: &egui::Context, state: SaveState, mirrored: bool) {
    let t = Tokens::get(ctx);
    let (text, color) = match state {
        SaveState::Saved => (tr("Saved"), t.text_secondary),
        SaveState::Saving => (tr("Saving…"), t.text_secondary),
        SaveState::Retrying => (tr("Not saved, retrying"), t.danger),
    };
    let (corner, x) = if mirrored { (Align2::LEFT_TOP, CORNER_ROOM) } else { (Align2::RIGHT_TOP, -CORNER_ROOM) };
    Area::new(Id::unique("figcraft_document_save_state")).order(Order::Middle).anchor(corner, [x, 0.0]).interactable(false).show(ctx, |ui| {
        ui.set_height(crate::tabs::HEIGHT);
        ui.horizontal_centered(|ui| {
            let shown = ui.label(RichText::new(text).font(regular(12.0)).color(color));
            crate::a11y::announce(&shown, text);
        });
    });
}

/// What to tell the user while the document isn't open.
pub fn opening_message(opening: Opening) -> &'static str {
    match opening {
        Opening::Reading => tr("Opening…"),
        Opening::Retrying => tr("The saved document can't be read right now. Trying again…"),
        Opening::Unreadable => tr("This document couldn't be opened. It may be damaged, or saved by a newer version. Nothing was changed."),
    }
}
