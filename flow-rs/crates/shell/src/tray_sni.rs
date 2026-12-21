//! The tray icon on Linux: a StatusNotifierItem, which desktops show over
//! D-Bus. A left click opens the same menu as a right click; the protocol has
//! no double click, so Settings is reached through the menu.
//!
//! Stock GNOME shows no tray icons: they need the "AppIndicator and
//! KStatusNotifierItem Support" extension. Without it the item waits, costing
//! nothing, and appears as soon as the extension is turned on.

use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender, unbounded};
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{Icon, MenuItem, OfflineReason, ToolTip};
use parking_lot::Mutex;

use crate::tray::{Check, MenuEntry, PAUSED_PNG, TRAY_PNG, TrayAction, TrayState, build_menu, decode_rgba, tooltip};

type OnAction = Arc<dyn Fn(TrayAction) + Send + Sync>;

enum Command {
    Update(Box<TrayState>),
    Destroy,
}

/// The tray icon. Methods only queue work for the tray thread.
pub struct Tray {
    tx: Sender<Command>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Tray {
    /// Adds the icon (no menu or tooltip until the first `update`).
    pub fn create(on_action: Arc<dyn Fn(TrayAction) + Send + Sync>) -> Self {
        let (tx, rx) = unbounded();
        let thread = std::thread::Builder::new()
            .name("flow-tray".into())
            .spawn(move || run(rx, on_action))
            .map_err(|err| log::error!(target: "tray", "could not start the tray thread: {err}"))
            .ok();
        Self { tx, thread: Mutex::new(thread) }
    }

    fn send(&self, command: Command) {
        // Fails only once the tray thread has ended.
        let _ = self.tx.send(command);
    }

    /// Rebuilds the menu, icon and tooltip.
    pub fn update(&self, state: TrayState) {
        self.send(Command::Update(Box::new(state)));
    }

    /// Removes the icon and ends the tray thread.
    pub fn destroy(&self) {
        self.send(Command::Destroy);
        if let Some(thread) = self.thread.lock().take() {
            let _ = thread.join();
        }
    }

    /// The window that owns the icon: none here, the icon lives on D-Bus.
    pub fn window(&self) -> Option<isize> {
        None
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn run(rx: Receiver<Command>, on_action: OnAction) {
    // With `assume_sni_available` a missing tray host is not an error: the item
    // waits for one (see `watcher_offline`).
    let handle = match Item::new(on_action).assume_sni_available(true).spawn() {
        Ok(handle) => handle,
        Err(err) => {
            log::warn!(target: "tray", "no tray icon: {err}");
            return;
        }
    };
    for command in rx {
        match command {
            Command::Update(state) => {
                handle.update(|item| item.state = Some(*state));
            }
            Command::Destroy => break,
        }
    }
    handle.shutdown().wait();
}

/// What the desktop asks about the icon.
struct Item {
    on_action: OnAction,
    state: Option<TrayState>,
    icon: Vec<Icon>,
    paused_icon: Vec<Icon>,
}

impl Item {
    fn new(on_action: OnAction) -> Self {
        let icons = |set: &[&[u8]; 3]| -> Vec<Icon> { set.iter().filter_map(|png| argb_icon(png)).collect() };
        Self { on_action, state: None, icon: icons(&TRAY_PNG), paused_icon: icons(&PAUSED_PNG) }
    }

    fn choose(&self, action: &Option<TrayAction>) {
        if let Some(action) = action {
            (self.on_action)(action.clone());
        }
    }
}

impl ksni::Tray for Item {
    /// A left click opens the menu.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "flow".into()
    }

    fn title(&self) -> String {
        "Flow".into()
    }

    /// Every size, for the desktop to pick from.
    fn icon_pixmap(&self) -> Vec<Icon> {
        let paused = self.state.as_ref().is_some_and(|s| s.paused);
        if paused { self.paused_icon.clone() } else { self.icon.clone() }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip { title: self.state.as_ref().map(tooltip).unwrap_or_default(), ..ToolTip::default() }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.state.as_ref().map(|state| menu_items(build_menu(state))).unwrap_or_default()
    }

    fn watcher_online(&self) {
        log::info!(target: "tray", "the desktop's tray is available; showing the icon");
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        match reason {
            OfflineReason::Error(err) => log::warn!(
                target: "tray",
                "this desktop shows no tray icons ({err}); on GNOME they need the \
                 \"AppIndicator and KStatusNotifierItem Support\" extension. The icon appears once it is on"
            ),
            // The panel restarted or its tray was turned off; it may come back.
            _ => log::info!(target: "tray", "the desktop's tray went away"),
        }
        true
    }
}

/// Labels go to D-Bus menus, where `_` marks a mnemonic.
fn menu_text(label: String) -> String {
    label.replace('_', "__")
}

/// The shared menu as StatusNotifierItem entries.
fn menu_items(entries: Vec<MenuEntry>) -> Vec<MenuItem<Item>> {
    entries
        .into_iter()
        .map(|entry| match entry {
            MenuEntry::Separator => MenuItem::Separator,
            MenuEntry::Submenu { label, items } => {
                SubMenu { label: menu_text(label), submenu: menu_items(items), ..SubMenu::default() }.into()
            }
            MenuEntry::Item { label, enabled, check, action } => {
                let label = menu_text(label);
                match check {
                    Check::None => {
                        let activate = Box::new(move |item: &mut Item| item.choose(&action));
                        StandardItem { label, enabled, activate, ..StandardItem::default() }.into()
                    }
                    Check::Checkbox(checked) => {
                        let activate = Box::new(move |item: &mut Item| item.choose(&action));
                        CheckmarkItem { label, enabled, checked, activate, ..CheckmarkItem::default() }.into()
                    }
                    // A group per item: a separator splits the models, and a group always
                    // has a selection unless it points past the end.
                    Check::Radio(checked) => RadioGroup {
                        selected: if checked { 0 } else { usize::MAX },
                        select: Box::new(move |item: &mut Item, _| item.choose(&action)),
                        options: vec![RadioItem { label, enabled, ..RadioItem::default() }],
                    }
                    .into(),
                }
            }
        })
        .collect()
}

/// A PNG as the protocol's ARGB32 in network byte order (not premultiplied).
fn argb_icon(png: &[u8]) -> Option<Icon> {
    let Some((width, height, rgba)) = decode_rgba(png) else {
        log::warn!(target: "tray", "could not decode a tray icon");
        return None;
    };
    Some(Icon { width: i32::try_from(width).ok()?, height: i32::try_from(height).ok()?, data: argb(&rgba) })
}

fn argb(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, a]| [a, r, g, b]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::TrayModel;
    use ksni::Tray as _;

    fn model(id: &str, name: &str, cloud: bool) -> TrayModel {
        TrayModel { id: id.into(), name: name.into(), cloud }
    }

    fn state() -> TrayState {
        TrayState {
            active_model_id: "base".into(),
            models: vec![model("base", "Whisper base_en", false), model("groq", "Groq", true)],
            has_last: true,
            ..TrayState::default()
        }
    }

    fn item() -> (Item, Receiver<TrayAction>) {
        let (tx, rx) = unbounded();
        let on_action = move |action| {
            let _ = tx.send(action);
        };
        (Item::new(Arc::new(on_action)), rx)
    }

    /// One line per entry: what a desktop would show.
    fn describe(items: &[MenuItem<Item>], out: &mut Vec<String>) {
        for item in items {
            match item {
                MenuItem::Separator => out.push("-".into()),
                MenuItem::Standard(i) => out.push(format!("{} enabled={}", i.label, i.enabled)),
                MenuItem::Checkmark(i) => out.push(format!("[{}] {} enabled={}", i.checked, i.label, i.enabled)),
                MenuItem::RadioGroup(g) => {
                    for (n, option) in g.options.iter().enumerate() {
                        out.push(format!("({}) {} enabled={}", n == g.selected, option.label, option.enabled));
                    }
                }
                MenuItem::SubMenu(m) => {
                    out.push(format!("{} >", m.label));
                    describe(&m.submenu, out);
                    out.push("<".into());
                }
            }
        }
    }

    #[test]
    fn menu_carries_over_labels_checks_and_enabled_states() {
        let mut lines = Vec::new();
        describe(&menu_items(build_menu(&state())), &mut lines);
        assert_eq!(
            lines,
            [
                "Model: Whisper base__en >",
                "(true) Whisper base__en enabled=true",
                "-",
                "(false) Groq enabled=true",
                "<",
                "-",
                "[false] Pause dictation enabled=true",
                "Copy last transcript enabled=true",
                "Retry last dictation enabled=false",
                "-",
                "Settings… enabled=true",
                "Quit Flow enabled=true",
            ]
        );
    }

    #[test]
    fn choosing_an_entry_reports_its_action() {
        let (mut item, actions) = item();
        let menu = menu_items(build_menu(&state()));
        for entry in &menu {
            match entry {
                MenuItem::Standard(i) => (i.activate)(&mut item),
                MenuItem::Checkmark(i) => (i.activate)(&mut item),
                MenuItem::SubMenu(m) => {
                    let Some(MenuItem::RadioGroup(groq)) = m.submenu.last() else { panic!("a radio item") };
                    (groq.select)(&mut item, 0);
                }
                _ => {}
            }
        }
        let chosen: Vec<TrayAction> = actions.try_iter().collect();
        assert_eq!(
            chosen,
            [
                TrayAction::ActivateModel("groq".into()),
                TrayAction::SetPaused(true),
                TrayAction::CopyLast,
                TrayAction::RetryLast,
                TrayAction::OpenSettings,
                TrayAction::Quit,
            ]
        );
    }

    #[test]
    fn icons_are_argb_in_network_order() {
        assert_eq!(argb(&[1, 2, 3, 4, 5, 6, 7, 8]), [4, 1, 2, 3, 8, 5, 6, 7]);
        let (item, _actions) = item();
        for icons in [&item.icon, &item.paused_icon] {
            let sizes: Vec<(i32, i32)> = icons.iter().map(|i| (i.width, i.height)).collect();
            assert_eq!(sizes, [(16, 16), (32, 32), (48, 48)]);
            for icon in icons {
                assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
            }
        }
        // The middle of the left bar is dark on the orange tile, both opaque.
        let icon = &item.icon[2];
        let pixel = |x: usize, y: usize| &icon.data[(y * 48 + x) * 4..][..4];
        let tile = pixel(24, 6);
        assert_eq!(tile[0], 255);
        assert!(tile[1] > 200 && tile[3] < 100, "orange, got {tile:?}");
    }

    #[test]
    fn icon_and_tooltip_follow_the_state() {
        let (mut item, _actions) = item();
        assert!(item.menu().is_empty());
        assert_eq!(item.tool_tip().title, "");
        item.state = Some(state());
        assert_eq!(item.tool_tip().title, "Flow — Whisper base_en");
        assert_eq!(item.icon_pixmap()[0].data, item.icon[0].data);
        item.state = Some(TrayState { paused: true, ..state() });
        assert_eq!(item.tool_tip().title, "Flow — paused");
        assert_eq!(item.icon_pixmap()[0].data, item.paused_icon[0].data);
    }

    #[test]
    fn works_without_a_tray_host() {
        // Whatever this machine has (a tray, only a bus, or neither), nothing
        // fails or blocks.
        let tray = Tray::create(Arc::new(|_| {}));
        tray.update(state());
        tray.destroy();
        tray.update(state());
        tray.destroy();
        assert!(tray.window().is_none());
    }
}
