//! What keeps an application resident while its windows are hidden: an icon
//! in the notification area, a system-wide hotkey, one instance per session.
//!
//! Win32 uses the shell's notification area and `RegisterHotKey`; GTK talks
//! D-Bus: a StatusNotifierItem with a dbusmenu, and the `GlobalShortcuts`
//! desktop portal (absent on some desktops, where creating the hotkey fails).

use inherit_methods_macro::inherit_methods;
use winio_elm::{Component, ComponentSender};
use winio_primitive::{Failable, ToolTip};

pub use crate::sys::TrayIconAction;
use crate::{
    sys,
    sys::{Error, Result},
};

/// An icon in the notification area, shown while this component lives.
///
/// It is a menu container: menu items created with the tray icon as their
/// parent make up the menu [`TrayIcon::popup`] shows.
#[derive(Debug)]
pub struct TrayIcon {
    widget: sys::TrayIcon,
}

impl Failable for TrayIcon {
    type Error = Error;
}

#[inherit_methods(from = "self.widget")]
impl ToolTip for TrayIcon {
    fn tooltip(&self) -> Result<String>;

    fn set_tooltip(&mut self, s: impl AsRef<str>) -> Result<()>;
}

#[inherit_methods(from = "self.widget")]
impl TrayIcon {
    /// Whether something shows the icon now. Always on Windows; on Linux
    /// only while a panel hosting StatusNotifierItems runs (GNOME needs the
    /// AppIndicator extension), so a window hidden without one is lost.
    pub fn is_hosted(&self) -> bool;

    /// Show the menu where the icon was last clicked. Returns when the menu
    /// closes; a chosen item reports its click through its own event.
    pub fn popup(&self) -> Result<()>;
}

/// Events of [`TrayIcon`].
#[derive(Debug)]
#[non_exhaustive]
pub enum TrayIconEvent {
    /// Clicked, or selected from the keyboard.
    Activate,
    /// Right-clicked, or the menu key pressed on it.
    ContextMenu,
}

/// Messages of [`TrayIcon`].
#[derive(Debug)]
#[non_exhaustive]
pub enum TrayIconMessage {}

impl Component for TrayIcon {
    type Error = Error;
    type Event = TrayIconEvent;
    type Init<'a> = ();
    type Message = TrayIconMessage;

    async fn init(_init: Self::Init<'_>, _sender: &ComponentSender<Self>) -> Result<Self> {
        Ok(Self {
            widget: sys::TrayIcon::new()?,
        })
    }

    async fn start(&mut self, sender: &ComponentSender<Self>) -> ! {
        loop {
            match self.widget.wait_action().await {
                TrayIconAction::Activate => sender.output(TrayIconEvent::Activate),
                TrayIconAction::ContextMenu => sender.output(TrayIconEvent::ContextMenu),
            }
        }
    }

    async fn update(
        &mut self,
        message: Self::Message,
        _sender: &ComponentSender<Self>,
    ) -> Result<bool> {
        match message {}
    }

    fn render(&mut self, _sender: &ComponentSender<Self>) -> Result<()> {
        Ok(())
    }
}

winio_handle::impl_as_menu_container!(TrayIcon, widget);

/// A system-wide hotkey, registered while this component lives.
#[derive(Debug)]
pub struct GlobalHotkey {
    widget: sys::GlobalHotkey,
}

impl Failable for GlobalHotkey {
    type Error = Error;
}

/// Events of [`GlobalHotkey`].
#[derive(Debug)]
#[non_exhaustive]
pub enum GlobalHotkeyEvent {
    /// The combination was pressed.
    Pressed,
}

/// Messages of [`GlobalHotkey`].
#[derive(Debug)]
#[non_exhaustive]
pub enum GlobalHotkeyMessage {}

impl Component for GlobalHotkey {
    type Error = Error;
    type Event = GlobalHotkeyEvent;
    /// The combination, e.g. `"Ctrl+Alt+Space"`: modifiers `Ctrl`, `Alt`,
    /// `Shift`, `Win`/`Super`, then one key. Fails if it does not parse or
    /// another program holds it.
    type Init<'a> = &'a str;
    type Message = GlobalHotkeyMessage;

    async fn init(init: Self::Init<'_>, _sender: &ComponentSender<Self>) -> Result<Self> {
        Ok(Self {
            widget: sys::GlobalHotkey::new(init)?,
        })
    }

    async fn start(&mut self, sender: &ComponentSender<Self>) -> ! {
        loop {
            self.widget.wait().await;
            sender.output(GlobalHotkeyEvent::Pressed);
        }
    }

    async fn update(
        &mut self,
        message: Self::Message,
        _sender: &ComponentSender<Self>,
    ) -> Result<bool> {
        match message {}
    }

    fn render(&mut self, _sender: &ComponentSender<Self>) -> Result<()> {
        Ok(())
    }
}

/// One process per application id and session.
///
/// Create it first thing. In a second instance [`SingleInstance::is_primary`]
/// is `false`: call [`SingleInstance::activate_primary`] (unless the start is
/// a quiet one, e.g. autostart) and exit. The first instance gets
/// [`SingleInstanceEvent::Activated`] then and should show its window.
///
/// Win32: a named mutex and a hidden window titled after the id. GTK:
/// `GApplication` registration on the session bus.
#[derive(Debug)]
pub struct SingleInstance {
    widget: sys::SingleInstance,
}

impl Failable for SingleInstance {
    type Error = Error;
}

impl SingleInstance {
    /// Whether this process is the first instance.
    pub fn is_primary(&self) -> bool {
        self.widget.is_primary()
    }

    /// From a second instance: ask the first one to show itself. It may
    /// take the foreground, as this process got it from being launched.
    pub fn activate_primary(&self) -> Result<()> {
        self.widget.activate_primary()
    }
}

/// Events of [`SingleInstance`].
#[derive(Debug)]
#[non_exhaustive]
pub enum SingleInstanceEvent {
    /// A later instance asked this one to show itself.
    Activated,
}

/// Messages of [`SingleInstance`].
#[derive(Debug)]
#[non_exhaustive]
pub enum SingleInstanceMessage {}

impl Component for SingleInstance {
    type Error = Error;
    type Event = SingleInstanceEvent;
    /// The application id, e.g. `"com.example.app"`. On GTK it must be the
    /// one given to `App::builder().name`, which registers under it.
    type Init<'a> = &'a str;
    type Message = SingleInstanceMessage;

    async fn init(init: Self::Init<'_>, _sender: &ComponentSender<Self>) -> Result<Self> {
        Ok(Self {
            widget: sys::SingleInstance::new(init)?,
        })
    }

    async fn start(&mut self, sender: &ComponentSender<Self>) -> ! {
        loop {
            self.widget.wait_activated().await;
            sender.output(SingleInstanceEvent::Activated);
        }
    }

    async fn update(
        &mut self,
        message: Self::Message,
        _sender: &ComponentSender<Self>,
    ) -> Result<bool> {
        match message {}
    }

    fn render(&mut self, _sender: &ComponentSender<Self>) -> Result<()> {
        Ok(())
    }
}
