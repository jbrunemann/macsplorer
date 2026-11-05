//! The question Shift+Delete asks before removing items for good: Windows
//! 2000's "Confirm File Delete", "Confirm Folder Delete" and "Confirm
//! Multiple File Delete", in their own borderless window. That Explorer asks
//! is traced (`macsplorer_core::purge`: the delete runs without
//! `FOF_NOCONFIRMATION`); the strings are in shell32's MUI file, which isn't
//! analyzed, so the wording and layout are Windows 2000's from memory, in
//! the form it used when the Recycle Bin was not involved.

use eframe::egui;
use egui::{Align, Key, Layout, Rect, Sense, Ui, pos2, vec2};

use macsplorer_core::listing::Entry;
use macsplorer_core::rename::RenameKind;

use crate::conflict_dialog::paragraph;
use crate::icons::{FileIcons, IconState};
use crate::theme::{self, Bevel};

const WIDTH: f32 = 400.0;
const HEIGHT: f32 = 132.0;
const FRAME: f32 = 4.0;
const BUTTON: egui::Vec2 = vec2(75.0, 23.0);
/// Where the text starts, right of the dialog's icon.
const TEXT_X: f32 = 58.0;

pub struct DeleteDialog {
    viewport: egui::ViewportId,
    /// What would be deleted, in the order of the list.
    items: Vec<Entry>,
}

impl DeleteDialog {
    pub fn new(items: Vec<Entry>) -> Self {
        Self { viewport: egui::ViewportId::from_hash_of("confirm-delete"), items }
    }

    pub fn size() -> egui::Vec2 {
        vec2(WIDTH, HEIGHT)
    }

    /// The paths to delete.
    pub fn paths(&self) -> Vec<std::path::PathBuf> {
        self.items.iter().map(|e| e.path.clone()).collect()
    }

    /// The caption and the question, as Windows words them.
    pub fn text(&self) -> (&'static str, String) {
        match self.items.as_slice() {
            [one] if one.kind == RenameKind::Folder => {
                ("Confirm Folder Delete", format!("Are you sure you want to remove the folder '{}' and all its contents?", one.name))
            }
            [one] => ("Confirm File Delete", format!("Are you sure you want to delete '{}'?", one.name)),
            many => ("Confirm Multiple File Delete", format!("Are you sure you want to delete these {} items?", many.len())),
        }
    }

    /// Shows the dialog in its own window for this frame; `Some(true)` once
    /// Yes was chosen, `Some(false)` for No.
    pub fn show(&mut self, ctx: &egui::Context, icons: &mut FileIcons) -> Option<bool> {
        let builder = egui::ViewportBuilder::default()
            .with_title(self.text().0)
            .with_inner_size(Self::size())
            .with_resizable(false)
            .with_minimize_button(false)
            .with_maximize_button(false)
            .with_decorations(false);
        ctx.show_viewport_immediate(self.viewport, builder, |ui, _| {
            if ui.input(|i| i.viewport().close_requested()) {
                return Some(false);
            }
            self.ui(ui, icons)
        })
    }

    /// Draws the whole window: frame, caption, the question, Yes and No.
    pub fn ui(&mut self, ui: &mut Ui, icons: &mut FileIcons) -> Option<bool> {
        let (title, question) = self.text();
        let (outer, _) = ui.allocate_exact_size(Self::size(), Sense::hover());
        let p = ui.painter();
        p.rect_filled(outer, 0.0, theme::color::face());
        theme::bevel(p, outer, Bevel::Raised);
        let inner = outer.shrink(FRAME);
        let mut caption = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::Min)));
        theme::dialog_title_bar(&mut caption, title);

        let top = inner.top() + 18.0 + 14.0;
        if let Some(first) = self.items.first() {
            icons.paint_large(ui, Rect::from_min_size(pos2(inner.left() + 14.0, top), vec2(32.0, 32.0)), first, IconState::Normal);
        }
        paragraph(ui, inner.left() + TEXT_X, inner.right() - 14.0, top + 2.0, &question);

        // Yes and No, centered along the bottom.
        let gap = 6.0;
        let row = 2.0 * BUTTON.x + gap;
        let bottom = inner.bottom() - 11.0 - BUTTON.y;
        let mut x = inner.center().x - row / 2.0;
        let (enter, escape, y_key, n_key) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape), i.key_pressed(Key::Y), i.key_pressed(Key::N)));
        let mut answer = None;
        for (label, choice, default, key) in [("Yes", true, true, enter || y_key), ("No", false, false, escape || n_key)] {
            let rect = Rect::from_min_size(pos2(x, bottom), BUTTON);
            x += BUTTON.x + gap;
            if (theme::push_button(ui, rect, label, true, default).clicked() || key) && answer.is_none() {
                answer = Some(choice);
            }
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: RenameKind) -> Entry {
        Entry {
            name: name.into(),
            path: std::path::PathBuf::from("/x").join(name),
            kind,
            size: None,
            modified: None,
            created: None,
            accessed: None,
            mode: 0,
            owner: String::new(),
            group: String::new(),
            comment: None,
            hidden: false,
            custom_icon: false,
            folder_style: None,
            branch: None,
            link: None,
        }
    }

    #[test]
    fn the_question_follows_what_is_selected() {
        let file = DeleteDialog::new(vec![entry("a.txt", RenameKind::File)]);
        assert_eq!(file.text(), ("Confirm File Delete", "Are you sure you want to delete 'a.txt'?".to_owned()));
        let folder = DeleteDialog::new(vec![entry("src", RenameKind::Folder)]);
        assert_eq!(folder.text(), ("Confirm Folder Delete", "Are you sure you want to remove the folder 'src' and all its contents?".to_owned()));
        // An app is one item to the user, so it's asked about like a file.
        let app = DeleteDialog::new(vec![entry("Mail.app", RenameKind::Package)]);
        assert_eq!(app.text().0, "Confirm File Delete");
        let several = DeleteDialog::new(vec![entry("a", RenameKind::File), entry("b", RenameKind::Folder), entry("c", RenameKind::File)]);
        assert_eq!(several.text(), ("Confirm Multiple File Delete", "Are you sure you want to delete these 3 items?".to_owned()));
    }
}
