//! What keeps an application resident without a window, over D-Bus (GTK has
//! no API for either): a StatusNotifierItem with its menu exported as
//! `com.canonical.dbusmenu`, the `GlobalShortcuts` desktop portal, and
//! single-instance through `GApplication` registration.
//!
//! Wayland hands focus only with an XDG activation token. A tray host may
//! give one (`ProvideXdgActivationToken`) and so may the portal (the
//! `activation_token` option of `Activated`); it is kept in
//! [`ACTIVATION_TOKEN`] and [`crate::Window::activate`] spends it.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
};

use gtk4::{
    gio::{self, prelude::*},
    glib::{self, Variant, VariantTy, variant::ToVariant},
};
use winio_callback::Callback;
use winio_handle::{AsMenuContainer, BorrowedMenuContainer};

use crate::{
    Error, GlobalRuntime, Result,
    menu::{ACTION_PREFIX, ACTIONS},
    runtime::APP,
};

thread_local! {
    /// The last activation token a tray host or the portal handed over.
    pub(crate) static ACTIVATION_TOKEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn session_bus() -> Result<gio::DBusConnection> {
    Ok(gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?)
}

fn interface(xml: &str, name: &str) -> Result<gio::DBusInterfaceInfo> {
    gio::DBusNodeInfo::for_xml(xml)?
        .lookup_interface(name)
        .ok_or(Error::NotSupported)
}

/// What happened to a [`TrayIcon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconAction {
    /// Clicked, or selected from the keyboard.
    Activate,
    /// Asked for the menu (hosts that render the exported menu themselves do
    /// not ask).
    ContextMenu,
}

const SNI_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";

const SNI_XML: &str = r#"<node><interface name="org.kde.StatusNotifierItem">
  <property name="Category" type="s" access="read"/>
  <property name="Id" type="s" access="read"/>
  <property name="Title" type="s" access="read"/>
  <property name="Status" type="s" access="read"/>
  <property name="WindowId" type="i" access="read"/>
  <property name="IconName" type="s" access="read"/>
  <property name="IconPixmap" type="a(iiay)" access="read"/>
  <property name="IconThemePath" type="s" access="read"/>
  <property name="OverlayIconName" type="s" access="read"/>
  <property name="AttentionIconName" type="s" access="read"/>
  <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
  <property name="ItemIsMenu" type="b" access="read"/>
  <property name="Menu" type="o" access="read"/>
  <method name="ContextMenu"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
  <method name="Activate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
  <method name="SecondaryActivate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
  <method name="Scroll"><arg name="delta" type="i" direction="in"/><arg name="orientation" type="s" direction="in"/></method>
  <method name="ProvideXdgActivationToken"><arg name="token" type="s" direction="in"/></method>
  <signal name="NewTitle"/>
  <signal name="NewIcon"/>
  <signal name="NewToolTip"/>
  <signal name="NewStatus"><arg name="status" type="s"/></signal>
</interface></node>"#;

const MENU_XML: &str = r#"<node><interface name="com.canonical.dbusmenu">
  <property name="Version" type="u" access="read"/>
  <property name="TextDirection" type="s" access="read"/>
  <property name="Status" type="s" access="read"/>
  <property name="IconThemePath" type="as" access="read"/>
  <method name="GetLayout">
    <arg type="i" name="parentId" direction="in"/><arg type="i" name="recursionDepth" direction="in"/>
    <arg type="as" name="propertyNames" direction="in"/>
    <arg type="u" name="revision" direction="out"/><arg type="(ia{sv}av)" name="layout" direction="out"/>
  </method>
  <method name="GetGroupProperties">
    <arg type="ai" name="ids" direction="in"/><arg type="as" name="propertyNames" direction="in"/>
    <arg type="a(ia{sv})" name="properties" direction="out"/>
  </method>
  <method name="GetProperty">
    <arg type="i" name="id" direction="in"/><arg type="s" name="name" direction="in"/>
    <arg type="v" name="value" direction="out"/>
  </method>
  <method name="Event">
    <arg type="i" name="id" direction="in"/><arg type="s" name="eventId" direction="in"/>
    <arg type="v" name="data" direction="in"/><arg type="u" name="timestamp" direction="in"/>
  </method>
  <method name="EventGroup">
    <arg type="a(isvu)" name="events" direction="in"/><arg type="ai" name="idErrors" direction="out"/>
  </method>
  <method name="AboutToShow">
    <arg type="i" name="id" direction="in"/><arg type="b" name="needUpdate" direction="out"/>
  </method>
  <method name="AboutToShowGroup">
    <arg type="ai" name="ids" direction="in"/>
    <arg type="ai" name="updatesNeeded" direction="out"/><arg type="ai" name="idErrors" direction="out"/>
  </method>
  <signal name="ItemsPropertiesUpdated">
    <arg type="a(ia{sv})" name="updatedProps"/><arg type="a(ia{s})" name="removedProps"/>
  </signal>
  <signal name="LayoutUpdated"><arg type="u" name="revision"/><arg type="i" name="parent"/></signal>
</interface></node>"#;

/// One entry of the menu as dbusmenu shows it: the `gio::Menu` flattened,
/// sections turned into separators. Ids are positions + 1 (0 is the root).
#[derive(Debug, Clone)]
enum Entry {
    Item {
        label: String,
        action: Option<String>,
        target: Option<Variant>,
        enabled: bool,
        /// The checked state of a stateful boolean action (a
        /// `CheckMenuItem`), shown as a checkmark.
        checked: Option<bool>,
    },
    Separator,
}

fn flatten(model: &gio::MenuModel, out: &mut Vec<Entry>) {
    for i in 0..model.n_items() {
        if let Some(section) = model.item_link(i, "section") {
            if !out.is_empty() && !matches!(out.last(), Some(Entry::Separator)) {
                out.push(Entry::Separator);
            }
            flatten(&section, out);
            continue;
        }
        let label = model
            .item_attribute_value(i, "label", Some(VariantTy::STRING))
            .and_then(|v| v.get::<String>())
            .unwrap_or_default();
        let action = model
            .item_attribute_value(i, "action", Some(VariantTy::STRING))
            .and_then(|v| v.get::<String>());
        let target = model.item_attribute_value(i, "target", None);
        let name = action
            .as_deref()
            .map(|a| a.strip_prefix(&format!("{ACTION_PREFIX}.")).unwrap_or(a).to_string());
        let enabled = name
            .as_deref()
            .is_none_or(|n| ACTIONS.with(|g| g.is_action_enabled(n)));
        let checked = name
            .as_deref()
            .and_then(|n| ACTIONS.with(|g| g.action_state(n)))
            .and_then(|v| v.get::<bool>());
        out.push(Entry::Item {
            label,
            action,
            target,
            enabled,
            checked,
        });
    }
    if matches!(out.last(), Some(Entry::Separator)) {
        out.pop();
    }
}

fn entry_props(e: &Entry) -> HashMap<String, Variant> {
    let mut p = HashMap::new();
    match e {
        Entry::Separator => {
            p.insert("type".into(), "separator".to_variant());
        }
        Entry::Item {
            label,
            enabled,
            checked,
            ..
        } => {
            // dbusmenu marks mnemonics with `_`, like GTK.
            p.insert("label".into(), label.to_variant());
            p.insert("enabled".into(), enabled.to_variant());
            p.insert("visible".into(), true.to_variant());
            if let Some(checked) = checked {
                p.insert("toggle-type".into(), "checkmark".to_variant());
                p.insert("toggle-state".into(), i32::from(*checked).to_variant());
            }
        }
    }
    p
}

fn layout(entries: &[Entry]) -> Variant {
    let children: Vec<Variant> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            // `av` boxes each element once: the tuple goes in as it is.
            let none: Vec<Variant> = vec![];
            ((i + 1) as i32, entry_props(e), none).to_variant()
        })
        .collect();
    let mut root = HashMap::new();
    root.insert("children-display".to_string(), "submenu".to_variant());
    (0i32, root, children).to_variant()
}

fn activate_entry(e: &Entry) {
    if let Entry::Item {
        action: Some(a),
        target,
        enabled: true,
        ..
    } = e
    {
        let name = a.strip_prefix(&format!("{ACTION_PREFIX}.")).unwrap_or(a);
        ACTIONS.with(|g| g.activate_action(name, target.as_ref()));
    }
}

struct TrayState {
    tooltip: RefCell<String>,
    title: RefCell<String>,
    icon: RefCell<String>,
    revision: Cell<u32>,
    action: Callback<TrayIconAction>,
}

/// A StatusNotifierItem. Shown by KDE, the GNOME AppIndicator extension,
/// waybar, xfce and most other panels; a desktop without a tray host simply
/// shows nothing (and the item appears when a host starts).
#[derive(Debug)]
pub struct TrayIcon {
    conn: gio::DBusConnection,
    menu: gio::Menu,
    state: Rc<TrayState>,
    registrations: Vec<gio::RegistrationId>,
    owner: Option<gio::OwnerId>,
    watcher: Option<gio::WatcherId>,
    _menu_changed: glib::SignalHandlerId,
    /// On the process-wide action group, which outlives the tray: taken
    /// off it again in `drop`.
    action_handlers: Vec<glib::SignalHandlerId>,
}

impl std::fmt::Debug for TrayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrayState")
            .field("tooltip", &self.tooltip)
            .finish_non_exhaustive()
    }
}

static TRAY_COUNT: AtomicU32 = AtomicU32::new(0);

impl TrayIcon {
    pub fn new() -> Result<Self> {
        let conn = session_bus()?;
        let id = APP
            .with(|app| app.application_id().map(|s| s.to_string()))
            .unwrap_or_else(|| glib::prgname().map(|s| s.to_string()).unwrap_or_default());
        let state = Rc::new(TrayState {
            tooltip: RefCell::new(String::new()),
            title: RefCell::new(glib::application_name().map(|s| s.to_string()).unwrap_or_default()),
            // The application's own icon by its id when the theme has one,
            // as a .desktop file would name it.
            icon: RefCell::new(if id.is_empty() { "system-search".into() } else { id.clone() }),
            revision: Cell::new(1),
            action: Callback::new(),
        });
        let menu = gio::Menu::new();

        let sni = interface(SNI_XML, SNI_IFACE)?;
        let reg_sni = conn
            .register_object(SNI_PATH, &sni)
            .method_call({
                let state = Rc::clone(&state);
                move |_, _, _, _, method, params, invocation| {
                    match method {
                        "Activate" | "SecondaryActivate" => {
                            state.action.signal::<GlobalRuntime>(TrayIconAction::Activate);
                        }
                        "ContextMenu" => {
                            state.action.signal::<GlobalRuntime>(TrayIconAction::ContextMenu);
                        }
                        "ProvideXdgActivationToken" => {
                            if let Some((token,)) = params.get::<(String,)>() {
                                ACTIVATION_TOKEN.with_borrow_mut(|t| *t = Some(token));
                            }
                        }
                        _ => {}
                    }
                    invocation.return_value(None);
                }
            })
            .property({
                let state = Rc::clone(&state);
                let id = id.clone();
                move |_, _, _, _, prop| match prop {
                    "Category" => "ApplicationStatus".to_variant(),
                    "Id" => id.to_variant(),
                    "Title" => state.title.borrow().to_variant(),
                    "Status" => "Active".to_variant(),
                    "WindowId" => 0i32.to_variant(),
                    "IconName" => state.icon.borrow().to_variant(),
                    "IconPixmap" => Vec::<(i32, i32, Vec<u8>)>::new().to_variant(),
                    "IconThemePath" | "OverlayIconName" | "AttentionIconName" => "".to_variant(),
                    "ToolTip" => (
                        "",
                        Vec::<(i32, i32, Vec<u8>)>::new(),
                        state.tooltip.borrow().as_str(),
                        "",
                    )
                        .to_variant(),
                    "ItemIsMenu" => false.to_variant(),
                    "Menu" => glib::variant::ObjectPath::try_from(MENU_PATH.to_string())
                        .expect("valid path")
                        .to_variant(),
                    _ => "".to_variant(),
                }
            })
            .build()?;

        let dbusmenu = interface(MENU_XML, MENU_IFACE)?;
        let reg_menu = conn
            .register_object(MENU_PATH, &dbusmenu)
            .method_call({
                let state = Rc::clone(&state);
                let model = menu.clone().upcast::<gio::MenuModel>();
                move |_, _, _, _, method, params, invocation| {
                    let mut entries = vec![];
                    flatten(&model, &mut entries);
                    let reply = match method {
                        "GetLayout" => Some(Variant::tuple_from_iter([
                            // Not a Rust tuple: a `Variant` inside one
                            // turns into `v`, and GLib refuses a reply of
                            // the wrong type without answering at all.
                            state.revision.get().to_variant(),
                            layout(&entries),
                        ])),
                        "GetGroupProperties" => {
                            let ids: Vec<i32> = params
                                .child_value(0)
                                .get()
                                .unwrap_or_default();
                            let props: Vec<(i32, HashMap<String, Variant>)> = ids
                                .into_iter()
                                .filter_map(|id| {
                                    let e = entries.get((id as usize).checked_sub(1)?)?;
                                    Some((id, entry_props(e)))
                                })
                                .collect();
                            Some((props,).to_variant())
                        }
                        "GetProperty" => {
                            let (id, name): (i32, String) =
                                params.get().unwrap_or((0, String::new()));
                            let v = (id as usize)
                                .checked_sub(1)
                                .and_then(|i| entries.get(i))
                                .and_then(|e| entry_props(e).remove(&name))
                                .unwrap_or_else(|| "".to_variant());
                            Some((v,).to_variant())
                        }
                        "Event" => {
                            let id: i32 = params.child_value(0).get().unwrap_or(0);
                            let event: String = params.child_value(1).get().unwrap_or_default();
                            if event == "clicked"
                                && let Some(e) = (id as usize).checked_sub(1).and_then(|i| entries.get(i))
                            {
                                activate_entry(e);
                            }
                            None
                        }
                        "EventGroup" => {
                            let events: Vec<(i32, String, Variant, u32)> =
                                params.child_value(0).get().unwrap_or_default();
                            let mut errors = vec![];
                            for (id, event, _, _) in events {
                                match (id as usize).checked_sub(1).and_then(|i| entries.get(i)) {
                                    Some(e) if event == "clicked" => activate_entry(e),
                                    Some(_) => {}
                                    None => errors.push(id),
                                }
                            }
                            Some((errors,).to_variant())
                        }
                        "AboutToShow" => Some((false,).to_variant()),
                        "AboutToShowGroup" => {
                            Some((Vec::<i32>::new(), Vec::<i32>::new()).to_variant())
                        }
                        _ => None,
                    };
                    invocation.return_value(reply.as_ref());
                }
            })
            .property(|_, _, _, _, prop| match prop {
                "Version" => 3u32.to_variant(),
                "TextDirection" => "ltr".to_variant(),
                "Status" => "normal".to_variant(),
                "IconThemePath" => Vec::<String>::new().to_variant(),
                _ => "".to_variant(),
            })
            .build()?;

        // A changed menu: tell the host to fetch the layout again. So does a
        // changed item: a check item's state, an item's enabled flag — both
        // live in the action group, not in the menu model.
        let layout_updated = {
            let state = Rc::clone(&state);
            let conn = conn.clone();
            move || {
                let rev = state.revision.get() + 1;
                state.revision.set(rev);
                let _ = conn.emit_signal(
                    None,
                    MENU_PATH,
                    MENU_IFACE,
                    "LayoutUpdated",
                    Some(&(rev, 0i32).to_variant()),
                );
            }
        };
        let menu_changed = menu.connect_items_changed({
            let f = layout_updated.clone();
            move |_, _, _, _| f()
        });
        let action_handlers = ACTIONS.with(|g| {
            let f = layout_updated.clone();
            let state_changed = g.connect_action_state_changed(None, move |_, _, _| f());
            let f = layout_updated;
            let enabled_changed = g.connect_action_enabled_changed(None, move |_, _, _| f());
            [state_changed, enabled_changed]
        });

        let name = format!(
            "org.kde.StatusNotifierItem-{}-{}",
            std::process::id(),
            TRAY_COUNT.fetch_add(1, Ordering::Relaxed) + 1
        );
        let owner = gio::bus_own_name_on_connection(
            &conn,
            &name,
            gio::BusNameOwnerFlags::NONE,
            |_, _| {},
            |_, name| tracing_warn(&format!("lost the bus name {name}")),
        );
        // Register with the watcher now and whenever one (re)appears: a
        // panel that restarts forgets its items.
        let watcher = gio::bus_watch_name_on_connection(
            &conn,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            move |conn, _, _| {
                let name = name.clone();
                glib::spawn_future_local(async move {
                    if let Err(e) = conn
                        .call_future(
                            Some(WATCHER),
                            "/StatusNotifierWatcher",
                            WATCHER,
                            "RegisterStatusNotifierItem",
                            Some(&(name.as_str(),).to_variant()),
                            None,
                            gio::DBusCallFlags::NONE,
                            -1,
                        )
                        .await
                    {
                        tracing_warn(&format!("registering the tray item: {e}"));
                    }
                });
            },
            |_, _| {},
        );

        Ok(Self {
            conn,
            menu,
            state,
            registrations: vec![reg_sni, reg_menu],
            owner: Some(owner),
            watcher: Some(watcher),
            _menu_changed: menu_changed,
            action_handlers: action_handlers.into(),
        })
    }

    pub fn tooltip(&self) -> Result<String> {
        Ok(self.state.tooltip.borrow().clone())
    }

    pub fn set_tooltip(&mut self, s: impl AsRef<str>) -> Result<()> {
        *self.state.tooltip.borrow_mut() = s.as_ref().to_string();
        *self.state.title.borrow_mut() = s.as_ref().to_string();
        let _ = self.conn.emit_signal(None, SNI_PATH, SNI_IFACE, "NewToolTip", None);
        let _ = self.conn.emit_signal(None, SNI_PATH, SNI_IFACE, "NewTitle", None);
        Ok(())
    }

    /// Whether a tray host (a panel showing StatusNotifierItems) runs now.
    pub fn is_hosted(&self) -> bool {
        self.conn
            .call_sync(
                Some(WATCHER),
                "/StatusNotifierWatcher",
                "org.freedesktop.DBus.Properties",
                "Get",
                Some(&(WATCHER, "IsStatusNotifierHostRegistered").to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                1000,
                gio::Cancellable::NONE,
            )
            .ok()
            .and_then(|v| v.child_value(0).as_variant())
            .and_then(|v| v.get::<bool>())
            .unwrap_or(false)
    }

    /// The tray host renders the exported menu itself; a host that asks for
    /// it through `ContextMenu` gets nothing, as a Wayland client cannot
    /// place a menu on the screen by itself.
    pub fn popup(&self) -> Result<()> {
        Ok(())
    }

    pub async fn wait_action(&self) -> TrayIconAction {
        self.state.action.wait().await
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if let Some(w) = self.watcher.take() {
            gio::bus_unwatch_name(w);
        }
        if let Some(o) = self.owner.take() {
            gio::bus_unown_name(o);
        }
        for r in self.registrations.drain(..) {
            let _ = self.conn.unregister_object(r);
        }
        let handlers: Vec<_> = self.action_handlers.drain(..).collect();
        ACTIONS.with(|g| handlers.into_iter().for_each(|h| g.disconnect(h)));
    }
}

impl AsMenuContainer for TrayIcon {
    fn as_menu_container(&self) -> BorrowedMenuContainer<'_> {
        BorrowedMenuContainer::gtk(&self.menu)
    }
}

fn tracing_warn(msg: &str) {
    glib::g_warning!("winio", "{}", msg);
}

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";

/// A system-wide shortcut through the `GlobalShortcuts` desktop portal (KDE,
/// GNOME 48+, Hyprland, …). The desktop asks the user to confirm it once and
/// may change the combination; where no such portal exists, `new` fails.
#[derive(Debug)]
pub struct GlobalHotkey {
    pressed: Rc<Callback<()>>,
    _activated: gio::SignalSubscription,
}

static TOKEN_COUNT: AtomicU32 = AtomicU32::new(0);

impl GlobalHotkey {
    pub fn new(accel: &str) -> Result<Self> {
        let trigger = xdg_trigger(accel).ok_or(Error::NotSupported)?;
        let conn = session_bus()?;
        // The portal answers `version` only if it implements the interface.
        let version = conn.call_sync(
            Some(PORTAL),
            PORTAL_PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(SHORTCUTS, "version").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            gio::Cancellable::NONE,
        )?;
        let _ = version;

        let pressed = Rc::new(Callback::new());
        let session: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let activated = conn.subscribe_to_signal(
            Some(PORTAL),
            Some(SHORTCUTS),
            Some("Activated"),
            Some(PORTAL_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            {
                let pressed = Rc::clone(&pressed);
                let session = Rc::clone(&session);
                move |signal| {
                    let p = signal.parameters;
                    let handle: String = p.child_value(0).str().unwrap_or_default().to_string();
                    if session.borrow().as_deref() != Some(handle.as_str()) {
                        return;
                    }
                    let options: HashMap<String, Variant> =
                        p.child_value(3).get().unwrap_or_default();
                    if let Some(token) = options
                        .get("activation_token")
                        .and_then(|v| v.get::<String>())
                    {
                        ACTIVATION_TOKEN.with_borrow_mut(|t| *t = Some(token));
                    }
                    pressed.signal::<GlobalRuntime>(());
                }
            },
        );

        glib::spawn_future_local(async move {
            if let Err(e) = bind(&conn, &trigger, &session).await {
                tracing_warn(&format!("global shortcut {trigger}: {e}"));
            }
        });

        Ok(Self {
            pressed,
            _activated: activated,
        })
    }

    pub async fn wait(&self) {
        self.pressed.wait().await
    }
}

/// Calls a portal method that answers through a Request object, and waits
/// for that answer's results.
async fn request(
    conn: &gio::DBusConnection,
    method: &str,
    build: impl FnOnce(String) -> Variant,
) -> Result<HashMap<String, Variant>> {
    let token = format!(
        "winio{}_{}",
        std::process::id(),
        TOKEN_COUNT.fetch_add(1, Ordering::Relaxed)
    );
    // The request path is predictable, so subscribe before calling: the
    // answer can arrive before the call returns.
    let sender = conn
        .unique_name()
        .map(|s| s.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default();
    let path = format!("{PORTAL_PATH}/request/{sender}/{token}");
    let (tx, rx) = futures_channel_oneshot();
    let tx = RefCell::new(Some(tx));
    let _sub = conn.subscribe_to_signal(
        Some(PORTAL),
        Some(REQUEST),
        Some("Response"),
        Some(&path),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some(tx) = tx.borrow_mut().take() {
                let code: u32 = signal.parameters.child_value(0).get().unwrap_or(2);
                let results: HashMap<String, Variant> =
                    signal.parameters.child_value(1).get().unwrap_or_default();
                let _ = tx.send((code, results));
            }
        },
    );
    conn.call_future(
        Some(PORTAL),
        PORTAL_PATH,
        SHORTCUTS,
        method,
        Some(&build(token)),
        None,
        gio::DBusCallFlags::NONE,
        -1,
    )
    .await?;
    match rx.await {
        Some((0, results)) => Ok(results),
        _ => Err(Error::NotSupported),
    }
}

async fn bind(
    conn: &gio::DBusConnection,
    trigger: &str,
    session: &Rc<RefCell<Option<String>>>,
) -> Result<()> {
    let created = request(conn, "CreateSession", |token| {
        let mut o: HashMap<String, Variant> = HashMap::new();
        o.insert("handle_token".into(), token.to_variant());
        o.insert("session_handle_token".into(), format!("{token}s").to_variant());
        (o,).to_variant()
    })
    .await?;
    let handle = created
        .get("session_handle")
        .and_then(|v| v.str().map(str::to_string))
        .ok_or(Error::NotSupported)?;
    *session.borrow_mut() = Some(handle.clone());
    let path = glib::variant::ObjectPath::try_from(handle).map_err(|_| Error::NotSupported)?;
    // The portal's dialog names the application itself (from its id and
    // .desktop file); this says what the shortcut does.
    let description = match glib::application_name() {
        Some(app) => format!("Show {app}"),
        None => "Show the window".to_string(),
    };
    request(conn, "BindShortcuts", move |token| {
        let mut props: HashMap<String, Variant> = HashMap::new();
        props.insert("description".into(), description.to_variant());
        props.insert("preferred_trigger".into(), trigger.to_variant());
        let shortcuts = vec![("show".to_string(), props)];
        let mut o: HashMap<String, Variant> = HashMap::new();
        o.insert("handle_token".into(), token.to_variant());
        (path, shortcuts, "", o).to_variant()
    })
    .await?;
    Ok(())
}

/// A tiny oneshot over glib-free std types (the portal answers once).
fn futures_channel_oneshot<T>() -> (OneshotTx<T>, OneshotRx<T>) {
    let slot = Rc::new(RefCell::new((None, None::<std::task::Waker>)));
    (OneshotTx(Rc::clone(&slot)), OneshotRx(slot))
}

#[allow(clippy::type_complexity)]
struct OneshotTx<T>(Rc<RefCell<(Option<T>, Option<std::task::Waker>)>>);
#[allow(clippy::type_complexity)]
struct OneshotRx<T>(Rc<RefCell<(Option<T>, Option<std::task::Waker>)>>);

impl<T> OneshotTx<T> {
    fn send(self, v: T) -> std::result::Result<(), ()> {
        let mut s = self.0.borrow_mut();
        s.0 = Some(v);
        if let Some(w) = s.1.take() {
            w.wake();
        }
        Ok(())
    }
}

impl<T> std::future::Future for OneshotRx<T> {
    type Output = Option<T>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut s = self.0.borrow_mut();
        match s.0.take() {
            Some(v) => std::task::Poll::Ready(Some(v)),
            None => {
                s.1 = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
    }
}

/// `"Ctrl+Alt+Space"` → `"CTRL+ALT+space"`, the XDG shortcut format the
/// portal takes as `preferred_trigger`.
fn xdg_trigger(accel: &str) -> Option<String> {
    let parts: Vec<&str> = accel.split('+').map(str::trim).collect();
    let (key, mods) = parts.split_last()?;
    let mut out = vec![];
    for m in mods {
        out.push(match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "CTRL",
            "alt" => "ALT",
            "shift" => "SHIFT",
            "win" | "super" | "meta" | "logo" => "LOGO",
            _ => return None,
        });
    }
    let k = key.to_ascii_lowercase();
    let keysym = match k.as_str() {
        "space" => "space".to_string(),
        "enter" | "return" => "Return".into(),
        "tab" => "Tab".into(),
        "esc" | "escape" => "Escape".into(),
        "backspace" => "BackSpace".into(),
        "insert" => "Insert".into(),
        "delete" | "del" => "Delete".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "Page_Up".into(),
        "pagedown" => "Page_Down".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        _ => {
            let mut chars = k.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => c.to_string(),
                (Some('f'), Some(_)) => {
                    let n: u16 = k[1..].parse().ok()?;
                    if !(1..=24).contains(&n) {
                        return None;
                    }
                    format!("F{n}")
                }
                _ => return None,
            }
        }
    };
    let mut s = out.join("+");
    if !s.is_empty() {
        s.push('+');
    }
    s.push_str(&keysym);
    Some(s)
}

/// One process per application id and session, through `GApplication`'s
/// D-Bus registration. Needs the application id (`App::builder().name`).
#[derive(Debug)]
pub struct SingleInstance {
    primary: bool,
    activated: Rc<Callback<()>>,
}

impl SingleInstance {
    pub fn new(_id: &str) -> Result<Self> {
        let activated = Rc::new(Callback::new());
        let primary = APP.with(|app| -> Result<bool> {
            app.register(gio::Cancellable::NONE)?;
            if app.is_remote() {
                return Ok(false);
            }
            let activated = Rc::clone(&activated);
            app.connect_activate(move |_| activated.signal::<GlobalRuntime>(()));
            Ok(true)
        })?;
        Ok(Self { primary, activated })
    }

    pub fn is_primary(&self) -> bool {
        self.primary
    }

    /// From a second instance: ask the first to show itself. Its startup
    /// notification id, when the launcher set one, travels along, so the
    /// first may take the focus.
    pub fn activate_primary(&self) -> Result<()> {
        APP.with(|app| -> Result<()> {
            app.activate();
            // The call is queued on the connection; this process exits next.
            if let Some(conn) = app.dbus_connection() {
                conn.flush_sync(gio::Cancellable::NONE)?;
            }
            Ok(())
        })
    }

    pub async fn wait_activated(&self) {
        self.activated.wait().await
    }
}

#[cfg(test)]
mod tests {
    use super::xdg_trigger;

    #[test]
    fn triggers_convert() {
        assert_eq!(xdg_trigger("Ctrl+Alt+Space").as_deref(), Some("CTRL+ALT+space"));
        assert_eq!(xdg_trigger("Win+Shift+F").as_deref(), Some("LOGO+SHIFT+f"));
        assert_eq!(xdg_trigger("Alt+F12").as_deref(), Some("ALT+F12"));
        assert_eq!(xdg_trigger("Hyper+A"), None);
    }
}

#[cfg(test)]
mod layout_tests {
    use gtk4::glib::{Variant, variant::ToVariant};

    use super::{Entry, layout};

    #[test]
    fn layout_has_the_dbusmenu_type() {
        let entries = vec![
            Entry::Item {
                label: "Show".into(),
                action: None,
                target: None,
                enabled: true,
            },
            Entry::Separator,
        ];
        let l = layout(&entries);
        assert_eq!(l.type_().as_str(), "(ia{sv}av)");
        let child = l.child_value(2).child_value(0).as_variant().unwrap();
        assert_eq!(child.type_().as_str(), "(ia{sv}av)");
        let reply = Variant::tuple_from_iter([7u32.to_variant(), l]);
        assert_eq!(reply.type_().as_str(), "(u(ia{sv}av))");
    }
}
