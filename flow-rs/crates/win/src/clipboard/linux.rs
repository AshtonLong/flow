//! The Linux clipboard, through X11 (arboard). Wayland compositors mirror the
//! XWayland clipboard, which is what makes this work without window focus: a
//! Wayland client may only touch the clipboard while one of its windows has the
//! keyboard, and Flow never does.
//!
//! Only plain text and HTML are read, so only those can be put back after a
//! paste. Anything else that was on the clipboard (an image, copied files) is
//! replaced by the transcript for good.

use arboard::{GetExtLinux, LinuxClipboardKind, SetExtLinux};
use parking_lot::Mutex;
use x11rb::protocol::xproto::ConnectionExt;

use super::{Clipboard, ClipboardEntry, ClipboardError, ClipboardSnapshot, FIRST_REGISTERED_FORMAT, is_one_line};

const HTML_FORMAT: &str = "text/html";

/// X11 has no clipboard storage: whoever copied last serves the content on
/// request. arboard does so from a thread that ends when its last `Clipboard`
/// is dropped, taking the content with it, so one is kept for good.
static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

fn error_from(error: arboard::Error) -> ClipboardError {
    match error {
        arboard::Error::ClipboardOccupied => ClipboardError::Busy,
        error => ClipboardError::Failed(error.to_string()),
    }
}

fn with_clipboard<T>(
    f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, ClipboardError> {
    let mut slot = CLIPBOARD.lock();
    let clipboard = match &mut *slot {
        Some(clipboard) => clipboard,
        empty => empty.insert(arboard::Clipboard::new().map_err(error_from)?),
    };
    f(clipboard).map_err(error_from)
}

/// `None` when the clipboard holds nothing in the requested format.
fn if_available(result: Result<String, arboard::Error>) -> Result<Option<String>, arboard::Error> {
    match result {
        Ok(text) => Ok(Some(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether nobody owns the clipboard. arboard reports that and "holds an image" alike.
fn is_empty() -> Result<bool, Box<dyn std::error::Error>> {
    let (connection, _) = x11rb::connect(None)?;
    let atom = connection.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
    let owner = connection.get_selection_owner(atom)?.reply()?.owner;
    Ok(owner == x11rb::NONE)
}

/// Writes text that clipboard managers are asked to keep out of their history.
pub(crate) fn write_text_excluded(text: &str) -> Result<(), ClipboardError> {
    with_clipboard(|clipboard| clipboard.set().exclude_from_history().text(text))
}

fn html_entry(html: String) -> ClipboardEntry {
    ClipboardEntry::new(FIRST_REGISTERED_FORMAT, Some(HTML_FORMAT.into()), html.into_bytes())
}

/// The text and HTML among `entries`. Fails on any other format, before anything is overwritten.
fn text_and_html(entries: &[ClipboardEntry]) -> Result<(Option<String>, Option<String>), ClipboardError> {
    let (mut text, mut html) = (None, None);
    for entry in entries {
        if entry.is_text() {
            text = entry.as_text();
        } else if entry.name.as_deref() == Some(HTML_FORMAT) {
            html = Some(String::from_utf8_lossy(&entry.data).into_owned());
        } else {
            let name = entry.name.clone().unwrap_or_else(|| entry.format.to_string());
            return Err(ClipboardError::Failed(format!("cannot write the {name} format")));
        }
    }
    Ok((text, html))
}

/// The X11 clipboard, shared with Wayland apps by the compositor.
pub struct LinuxClipboard;

impl Clipboard for LinuxClipboard {
    fn read(&self) -> Result<ClipboardSnapshot, ClipboardError> {
        if is_empty().unwrap_or(false) {
            return Ok(ClipboardSnapshot { entries: Vec::new(), empty: true });
        }
        let (text, html) = with_clipboard(|clipboard| {
            Ok((if_available(clipboard.get().text())?, if_available(clipboard.get().html())?))
        })?;
        let mut entries = Vec::new();
        entries.extend(text.map(|text| ClipboardEntry::text(&text)));
        entries.extend(html.map(html_entry));
        Ok(ClipboardSnapshot { entries, empty: false })
    }

    fn read_text(&self) -> Result<String, ClipboardError> {
        with_clipboard(|clipboard| if_available(clipboard.get().text())).map(Option::unwrap_or_default)
    }

    fn write(&self, entries: &[ClipboardEntry]) -> Result<(), ClipboardError> {
        match text_and_html(entries)? {
            (text, Some(html)) => with_clipboard(|clipboard| clipboard.set().html(html, text)),
            (Some(text), None) => self.write_text(&text),
            (None, None) => Err(ClipboardError::Failed("nothing to write".into())),
        }
    }

    fn write_text(&self, text: &str) -> Result<(), ClipboardError> {
        with_clipboard(|clipboard| clipboard.set().text(text))
    }

    fn clear(&self) {
        let _ = with_clipboard(arboard::Clipboard::clear);
    }

    /// Selected text is also in the primary selection; such a line is not.
    fn is_unselected_line(&self, text: &str) -> bool {
        let primary =
            || with_clipboard(|clipboard| if_available(clipboard.get().clipboard(LinuxClipboardKind::Primary).text()));
        is_one_line(text) && !primary().is_ok_and(|selected| selected.as_deref() == Some(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_text_and_html_and_refuses_other_formats() {
        let text = ClipboardEntry::text("héllo 👋");
        let html = html_entry("<b>héllo</b>".into());
        let expected = (Some("héllo 👋".to_string()), Some("<b>héllo</b>".to_string()));
        assert_eq!(text_and_html(&[text.clone(), html]), Ok(expected));
        let image = ClipboardEntry::new(0xc001, Some("PNG".into()), vec![1]);
        assert_eq!(text_and_html(&[text, image]), Err(ClipboardError::Failed("cannot write the PNG format".into())));
    }

    #[test]
    fn html_beside_text_counts_as_more_than_plain_text() {
        // The inserter restores such a clipboard through `write`, keeping the formatting.
        let html = html_entry("<b>x</b>".into());
        assert!(!html.is_text() && !html.is_text_companion() && !html.is_exclusion_marker() && !html.is_ole());
    }

    #[test]
    fn missing_content_is_not_an_error() {
        assert_eq!(if_available(Err(arboard::Error::ContentNotAvailable)).ok(), Some(None));
        assert!(if_available(Err(arboard::Error::ConversionFailure)).is_err());
        assert_eq!(error_from(arboard::Error::ClipboardOccupied), ClipboardError::Busy);
    }

    /// Replaces the clipboard's text for a moment, so it only runs when asked for:
    /// `cargo test -p flow-win -- --ignored round_trips`. Skips a clipboard that
    /// holds anything it could not put back.
    #[test]
    #[ignore = "writes to the real clipboard"]
    fn round_trips_text_through_the_real_clipboard_and_restores_it() {
        let clipboard = LinuxClipboard;
        let saved = clipboard.read().unwrap();
        if !saved.empty && saved.entries.is_empty() {
            return;
        }
        let probe = "Flow clipboard test \u{2014} \u{1F44B}\nsecond line";
        let wrote = write_text_excluded(probe);
        let read_back = clipboard.read_text();
        let snapshot = clipboard.read();

        // Put the user's clipboard back before asserting anything.
        if saved.empty {
            clipboard.clear()
        } else {
            clipboard.write(&saved.entries).unwrap()
        }
        assert_eq!(clipboard.read().unwrap().entries, saved.entries);

        assert_eq!(wrote, Ok(()));
        assert_eq!(read_back.as_deref(), Ok(probe));
        assert_eq!(snapshot, Ok(ClipboardSnapshot { entries: vec![ClipboardEntry::text(probe)], empty: false }));
    }
}
