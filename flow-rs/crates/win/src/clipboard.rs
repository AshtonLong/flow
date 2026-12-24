//! The system clipboard, read out and written back in full. Stands in for
//! Electron's async `clipboard` API (`read`/`readText`/`write`/`writeText`/`clear`)
//! that `src/main/insert/inserter.ts` used, at the level of raw Win32 formats.
//! Linux text is carried in the same `CF_UNICODETEXT` entries.

use std::sync::Arc;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod win32;

#[cfg(target_os = "linux")]
pub use linux::LinuxClipboard;
#[cfg(target_os = "linux")]
pub(crate) use linux::write_text_excluded;
#[cfg(windows)]
pub use win32::Win32Clipboard;
#[cfg(windows)]
pub(crate) use win32::{open_clipboard, set_clipboard_data};

// Predefined clipboard formats (winuser.h).
pub const CF_TEXT: u32 = 1;
pub const CF_BITMAP: u32 = 2;
pub const CF_METAFILEPICT: u32 = 3;
pub const CF_OEMTEXT: u32 = 7;
pub const CF_DIB: u32 = 8;
pub const CF_PALETTE: u32 = 9;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_ENHMETAFILE: u32 = 14;
pub const CF_LOCALE: u32 = 16;
pub const CF_DIBV5: u32 = 17;
/// Registered (named) formats start here.
pub const FIRST_REGISTERED_FORMAT: u32 = 0xc000;

/// Marker formats written by `write_clipboard_excluded`; they carry no content of their own.
pub const EXCLUSION_FORMATS: [&str; 3] =
    ["ExcludeClipboardContentFromMonitorProcessing", "CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"];
/// OLE bookkeeping: these hold handles owned by the app that copied, and must not be written back.
pub const OLE_FORMATS: [&str; 2] = ["DataObject", "Ole Private Data"];
/// Registered formats that Electron reads as standard types (`text/html`, `text/rtf`,
/// `image/png`) rather than as raw OS formats.
pub const STANDARD_NAMED_FORMATS: [&str; 3] = ["HTML Format", "Rich Text Format", "PNG"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    /// Another process held the clipboard for longer than the retries allow.
    #[error("the clipboard is in use by another app")]
    Busy,
    #[error("{0}")]
    Failed(String),
}

/// One clipboard format and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardEntry {
    pub format: u32,
    /// The registered name, for formats from [`FIRST_REGISTERED_FORMAT`] up.
    pub name: Option<String>,
    pub data: Vec<u8>,
}

impl ClipboardEntry {
    pub fn new(format: u32, name: Option<String>, data: Vec<u8>) -> Self {
        Self { format, name, data }
    }

    /// Plain text (`CF_UNICODETEXT`).
    pub fn text(text: &str) -> Self {
        Self::new(CF_UNICODETEXT, None, encode_text(text))
    }

    pub fn is_text(&self) -> bool {
        self.format == CF_UNICODETEXT
    }

    /// The text, for a `CF_UNICODETEXT` entry.
    pub fn as_text(&self) -> Option<String> {
        self.is_text().then(|| decode_text(&self.data))
    }

    /// Formats Windows adds alongside plain text: the ANSI/OEM versions and the locale.
    pub fn is_text_companion(&self) -> bool {
        matches!(self.format, CF_TEXT | CF_OEMTEXT | CF_LOCALE)
    }

    fn name_in(&self, names: &[&str]) -> bool {
        self.name.as_deref().is_some_and(|name| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    /// One of the clipboard-history exclusion markers.
    pub fn is_exclusion_marker(&self) -> bool {
        self.name_in(&EXCLUSION_FORMATS)
    }

    /// OLE bookkeeping (`DataObject`, `Ole Private Data`).
    pub fn is_ole(&self) -> bool {
        self.name_in(&OLE_FORMATS)
    }

    /// An app-specific registered format: what Electron exposes as
    /// `electron application/osclipboard;format="…"`. Not every one can be written back.
    pub fn is_raw(&self) -> bool {
        self.name.is_some() && !self.name_in(&STANDARD_NAMED_FORMATS)
    }
}

/// The clipboard as read out in full.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipboardSnapshot {
    /// Every format that could be read, in clipboard order.
    pub entries: Vec<ClipboardEntry>,
    /// Nothing was on the clipboard at all (not even formats that could not be read).
    pub empty: bool,
}

/// The system clipboard. `Win32Clipboard` or `LinuxClipboard` in the app; fakes in tests.
pub trait Clipboard: Send + Sync {
    /// Every format on the clipboard, copied out. Formats that are GDI handles,
    /// synthesised duplicates or OLE bookkeeping are skipped. Fails only when the
    /// clipboard cannot be opened.
    fn read(&self) -> Result<ClipboardSnapshot, ClipboardError>;
    /// The clipboard's plain text, or an empty string when it holds none.
    fn read_text(&self) -> Result<String, ClipboardError>;
    /// Replaces the clipboard's content with these formats.
    fn write(&self, entries: &[ClipboardEntry]) -> Result<(), ClipboardError>;
    /// Replaces the clipboard's content with plain text.
    fn write_text(&self, text: &str) -> Result<(), ClipboardError>;
    fn clear(&self);
    /// Whether the text just copied is the whole line some code editors copy when
    /// nothing is selected.
    fn is_unselected_line(&self, _text: &str) -> bool {
        false
    }
}

/// One line and its line break: the shape of a line copied without selecting it.
fn is_one_line(text: &str) -> bool {
    text.strip_suffix('\n').is_some_and(|line| !line.contains('\n'))
}

/// The clipboard of this OS.
pub fn system_clipboard() -> Arc<dyn Clipboard> {
    #[cfg(windows)]
    return Arc::new(Win32Clipboard);
    #[cfg(target_os = "linux")]
    return Arc::new(LinuxClipboard);
}

/// UTF-16LE with the terminating NUL, as `CF_UNICODETEXT` holds it.
pub fn encode_text(text: &str) -> Vec<u8> {
    text.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect()
}

/// `CF_UNICODETEXT` bytes up to the first NUL.
pub fn decode_text(data: &[u8]) -> String {
    let (pairs, _) = data.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).take_while(|unit| *unit != 0).collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_text() {
        assert_eq!(encode_text("hi"), vec![b'h', 0, b'i', 0, 0, 0]);
        assert_eq!(decode_text(&encode_text("héllo 👋")), "héllo 👋");
        // Bytes after the NUL (a block rounded up) are ignored.
        assert_eq!(decode_text(&[b'a', 0, 0, 0, b'b', 0]), "a");
        assert_eq!(decode_text(&[]), "");
        assert_eq!(ClipboardEntry::text("x").as_text().as_deref(), Some("x"));
    }

    #[test]
    fn classifies_formats() {
        let named = |name: &str| ClipboardEntry::new(0xc123, Some(name.into()), Vec::new());
        assert!(ClipboardEntry::text("x").is_text());
        assert!(ClipboardEntry::new(CF_LOCALE, None, vec![9, 4, 0, 0]).is_text_companion());
        assert!(named("CanIncludeInClipboardHistory").is_exclusion_marker());
        assert!(named("excludeclipboardcontentfrommonitorprocessing").is_exclusion_marker());
        assert!(named("Ole Private Data").is_ole());
        assert!(named("DataObject").is_raw());
        assert!(named("Custom App Format").is_raw());
        assert!(!named("HTML Format").is_raw());
        assert!(!named("PNG").is_raw());
        assert!(!ClipboardEntry::new(CF_DIB, None, Vec::new()).is_raw());
    }
}
