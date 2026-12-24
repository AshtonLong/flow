//! Reads the text field Reflow is to write in, the one way that works in every
//! app: with the shortcuts a user would press to copy it. Apps refuse to copy
//! from password fields, so those are never read.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use flow_core::hotkeys::SIDED_MODIFIERS;
use flow_core::types::{FocusedApp, InsertFailure};
use tokio_util::sync::CancellationToken;

use super::{Inserter, MODIFIER_WAIT};
use crate::clipboard::ClipboardEntry;

/// How long an app gets to answer a copy. The usual sign of "nothing is
/// selected" is that it never does, so this is also what that costs.
pub const COPY_WAIT: Duration = Duration::from_millis(300);
pub const COPY_POLL: Duration = Duration::from_millis(15);

/// Not Ctrl+C, which stops the running program in a terminal.
const COPY: &str = "Ctrl+Insert";
const SELECT_TO_START: &str = "Ctrl+Shift+Home";
/// Lets go of the selection, with the cursor back at its end.
const TO_SELECTION_END: &str = "Right";
/// The same when there is nothing before the cursor, so nothing was selected: it
/// has nowhere to go. Without it LibreOffice stays in a state where it no longer copies.
const STAY_AT_START: &str = "Left";
const SELECT_TO_END: &str = "Ctrl+Shift+End";

/// Stands on the clipboard until the app replaces it.
const PLACEHOLDER: &str = "\u{2060}Flow is reading the text field\u{2060}";

/// The text in the focused field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FieldText {
    pub selection: Option<String>,
    /// What is before the cursor. Empty when something is selected or it could not be read.
    pub before: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    /// With nothing selected, select and copy the text before the cursor.
    pub before: bool,
    /// The window to read from. Unlike for an insertion, it is not brought back to the front.
    pub target: Option<FocusedApp>,
    pub cancel: CancellationToken,
}

impl Inserter {
    /// Reads the focused field. Blocking, and in turn with insertions, which use
    /// the clipboard too. The clipboard is put back after. Never panics.
    pub fn read(&self, options: &ReadOptions) -> Result<FieldText, InsertFailure> {
        let _turn = self.queue.enter();
        catch_unwind(AssertUnwindSafe(|| self.try_read(options))).unwrap_or(Err(InsertFailure::Failed))
    }

    fn try_read(&self, options: &ReadOptions) -> Result<FieldText, InsertFailure> {
        let (platform, cancel) = (&self.platform, &options.cancel);
        if !platform.available() {
            return Err(InsertFailure::Failed);
        }
        if let Some(blocked) = self.blocked_reason(options.target.as_ref()) {
            return Err(blocked);
        }
        // The keys of the Reflow shortcut itself: it fires while they are being let go.
        platform.wait_for_modifiers_up(MODIFIER_WAIT, Some(cancel));
        let held = SIDED_MODIFIERS.iter().any(|key| platform.is_key_down(key) == Some(true));
        if held || cancel.is_cancelled() {
            return Err(InsertFailure::Failed);
        }
        let moved =
            |target: &FocusedApp| platform.get_focused_app().is_none_or(|app| app.window_id != target.window_id);
        if options.target.as_ref().is_some_and(moved) {
            return Err(InsertFailure::NoTarget);
        }

        let saved = self.snapshot().ok_or(InsertFailure::Failed)?;
        let mut on_clipboard = Some(PLACEHOLDER.to_string());
        let field = self.read_field(options, &mut on_clipboard);
        self.restore(&saved, on_clipboard.as_deref());
        field
    }

    fn read_field(&self, options: &ReadOptions, on_clipboard: &mut Option<String>) -> Result<FieldText, InsertFailure> {
        if let Some(selection) = self.copy_selected(on_clipboard)? {
            return Ok(FieldText { selection: Some(selection), before: String::new() });
        }
        if !options.before || options.cancel.is_cancelled() {
            return Ok(FieldText::default());
        }
        if !self.platform.send_shortcut(SELECT_TO_START) {
            return Err(InsertFailure::Failed);
        }
        let before = self.copy_selected(on_clipboard);
        if matches!(before, Ok(Some(_))) && self.copied_from_libreoffice() {
            self.return_in_libreoffice(on_clipboard)?;
            return Ok(FieldText { selection: None, before: before?.unwrap_or_default() });
        }
        let let_go = if matches!(before, Ok(None)) { STAY_AT_START } else { TO_SELECTION_END };
        self.platform.send_shortcut(let_go);
        Ok(FieldText { selection: None, before: before?.unwrap_or_default() })
    }

    fn copied_from_libreoffice(&self) -> bool {
        let is_its_html = |entry: &ClipboardEntry| {
            matches!(entry.name.as_deref(), Some("HTML Format" | "text/html"))
                && String::from_utf8_lossy(&entry.data).contains("content=\"LibreOffice")
        };
        self.clipboard.read().is_ok_and(|copied| copied.entries.iter().any(is_its_html))
    }

    /// The arrow keys of LibreOffice Writer leave from the start of a selection
    /// made backwards, so none leads back to where the cursor was. Selecting
    /// forwards does if that was the end of the document. If it was not, the
    /// place is lost and nothing may be written there.
    fn return_in_libreoffice(&self, on_clipboard: &mut Option<String>) -> Result<(), InsertFailure> {
        if !self.platform.send_shortcut(SELECT_TO_END) {
            return Err(InsertFailure::Failed);
        }
        let after = self.copy_selected(on_clipboard);
        self.platform.send_shortcut(TO_SELECTION_END);
        if after?.is_some() { Err(InsertFailure::Failed) } else { Ok(()) }
    }

    /// What the app copies, or `None` when it copies nothing. Something without
    /// text, like an empty spreadsheet cell or a picture, is an empty string.
    /// `on_clipboard` follows what is there: `None` for something without text.
    fn copy_selected(&self, on_clipboard: &mut Option<String>) -> Result<Option<String>, InsertFailure> {
        if !self.platform.write_clipboard_excluded(PLACEHOLDER) {
            self.clipboard.write_text(PLACEHOLDER).map_err(|_| InsertFailure::Failed)?;
        }
        *on_clipboard = Some(PLACEHOLDER.into());
        if !self.platform.send_shortcut(COPY) {
            return Err(InsertFailure::Failed);
        }
        let mut answered = false;
        for _ in 0..COPY_WAIT.as_millis() / COPY_POLL.as_millis() {
            (self.sleep)(COPY_POLL);
            match self.clipboard.read_text() {
                Ok(text) if text == PLACEHOLDER => answered = false,
                Ok(text) if !text.is_empty() => {
                    *on_clipboard = Some(text.clone());
                    return Ok((!self.clipboard.is_unselected_line(&text)).then_some(text));
                }
                // Also what it looks like while the app is still writing it.
                _ => answered = true,
            }
        }
        if answered {
            *on_clipboard = None;
        }
        Ok(answered.then(String::new))
    }
}
