//! `org.gnome.Shell.ShowMonitorLabels` / `HideMonitorLabels`: the big number
//! GNOME shows in the corner of every screen while Settings > Displays is
//! open, so you can tell which screen is which. Settings sends connector ->
//! label; labels go away when it hides them or drops off the bus.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use gio::prelude::*;
use gtk4 as gtk;
use gtk::{gdk, glib};
use gtk::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use umoja_common::{blur, dbus, i18n, monitors};

const BUS_NAME: &str = "org.gnome.Shell";
const OBJECT_PATH: &str = "/org/gnome/Shell";
const XML: &str = r#"
<node>
  <interface name="org.gnome.Shell">
    <method name="ShowMonitorLabels">
      <arg type="a{sv}" name="params" direction="in"/>
    </method>
    <method name="ShowMonitorLabels2">
      <arg type="a{sv}" name="params" direction="in"/>
    </method>
    <method name="HideMonitorLabels"/>
  </interface>
</node>"#;

/// Space between a label and the screen edge, bar or dock.
const MARGIN: i32 = 16;

/// How long labels outlive a request to hide them. Settings hides them when
/// its window stops being active and shows them when it is active again, which
/// is both at once whenever one of its drop-downs opens: without a delay the
/// labels flashed on every screen, and windows came and went under the menu.
const HIDE_DELAY: Duration = Duration::from_millis(250);

/// Connector, text, and the monitor's object and place, in connector order.
type Shown = Vec<(String, String, gdk::Monitor, gdk::Rectangle)>;

thread_local! {
    static LABELS: RefCell<Vec<gtk::Window>> = const { RefCell::new(Vec::new()) };
    /// What the labels on screen were made from.
    static SHOWN: RefCell<Shown> = const { RefCell::new(Vec::new()) };
    /// The last labels Settings asked for, to bring back on returning to Displays.
    static LAST: RefCell<Option<HashMap<String, String>>> = const { RefCell::new(None) };
    static HIDE_TIMER: RefCell<Option<glib::SourceId>> = const { RefCell::new(None) };
    static OWNER: RefCell<Option<(String, Box<dyn FnOnce()>)>> = const { RefCell::new(None) };
}

pub fn own_name() {
    let on_bus = |conn: gio::DBusConnection, _: &str| {
        let info = gio::DBusNodeInfo::for_xml(XML).expect("valid XML");
        let iface = info.lookup_interface("org.gnome.Shell").expect("interface");
        let watch_conn = conn.clone();
        recheck_on_window_changes(&conn);
        let res = conn
            .register_object(OBJECT_PATH, &iface)
            .method_call(move |_, sender, _, _, method, params, invocation| match method {
                "ShowMonitorLabels" | "ShowMonitorLabels2" => {
                    let dict = params.child_value(0);
                    let labels: HashMap<String, String> = (0..dict.n_children())
                        .filter_map(|i| {
                            let entry = dict.child_value(i);
                            let key = entry.child_value(0).str()?.to_string();
                            let v = entry.child_value(1);
                            let v = v.as_variant().unwrap_or(v);
                            // gnome-control-center sends the number as an int32; accept
                            // strings too (other callers).
                            let text = v
                                .str()
                                .map(str::to_string)
                                .or_else(|| v.get::<i32>().map(|n| n.to_string()))
                                .or_else(|| v.get::<u32>().map(|n| n.to_string()))?;
                            Some((key, text))
                        })
                        .collect();
                    invocation.return_value(None);
                    let conn = watch_conn.clone();
                    // Settings asks for labels whenever its window gets focus,
                    // whatever page it is on; only Displays should show them.
                    settings_elsewhere(&conn, move |elsewhere| {
                        if elsewhere {
                            hide();
                        } else {
                            show(&labels);
                            LAST.with(|l| *l.borrow_mut() = Some(labels.clone()));
                        }
                    });
                    if let Some(sender) = sender {
                        watch_sender(&watch_conn, sender);
                    }
                }
                "HideMonitorLabels" => {
                    invocation.return_value(None);
                    hide_soon();
                }
                _ => invocation.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", method),
            })
            .build();
        if let Err(e) = res {
            tracing::warn!(error = %e, "could not export org.gnome.Shell");
        }
    };
    let id = gio::bus_own_name(
        gio::BusType::Session,
        BUS_NAME,
        gio::BusNameOwnerFlags::ALLOW_REPLACEMENT,
        on_bus,
        |_, _| {},
        |_, name| tracing::debug!(name, "did not get bus name"),
    );
    std::mem::forget(id);
}

/// Hide the labels if whoever asked for them leaves without hiding them.
fn watch_sender(conn: &gio::DBusConnection, sender: &str) {
    OWNER.with(|o| {
        let mut o = o.borrow_mut();
        if o.as_ref().is_some_and(|(s, _)| s == sender) {
            return;
        }
        if let Some((_, unwatch)) = o.take() {
            unwatch();
        }
        let id = gio::bus_watch_name_on_connection(
            conn,
            sender,
            gio::BusNameWatcherFlags::NONE,
            |_, _, _| {},
            |_, _| {
                LAST.with(|l| *l.borrow_mut() = None);
                hide();
            },
        );
        // gio doesn't export the id's type by name, so keep how to undo it.
        *o = Some((sender.to_string(), Box::new(move || gio::bus_unwatch_name(id))));
    });
}

/// The labels to show, for the monitors that are there.
fn wanted(labels: &HashMap<String, String>) -> Shown {
    let mut wanted: Shown = labels
        .iter()
        .filter_map(|(connector, text)| {
            let monitor = monitors::by_connector(connector)?;
            let place = monitor.geometry();
            Some((connector.clone(), text.clone(), monitor, place))
        })
        .collect();
    wanted.sort_by(|a, b| a.0.cmp(&b.0));
    wanted
}

fn show(labels: &HashMap<String, String>) {
    cancel_hide();
    let wanted = wanted(labels);
    if !wanted.is_empty() && SHOWN.with(|s| *s.borrow() == wanted) {
        return;
    }
    hide();
    let Some(app) = gio::Application::default().and_then(|a| a.downcast::<gtk::Application>().ok())
    else {
        return;
    };
    for (_, text, monitor, _) in &wanted {
        let window = gtk::Window::builder()
            .application(&app)
            .css_classes(["umoja-monitor-label"])
            .decorated(false)
            .resizable(false)
            .can_focus(false)
            .build();
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace("umoja-monitor-label");
        blur::blur_behind(&window);
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_monitor(monitor);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Left, true);
        // Clear of the top bar and dock, and off the edge, so that the whole
        // rounded box shows.
        window.set_exclusive_zone(0);
        window.set_margin(Edge::Top, MARGIN);
        window.set_margin(Edge::Left, MARGIN);
        let label = gtk::Label::new(Some(text));
        label.add_css_class("monitor-label");
        window.set_child(Some(&label));
        window.connect_realize(|w| {
            if let Some(surface) = w.surface() {
                surface.set_input_region(&gtk::cairo::Region::create());
            }
        });
        window.connect_map(|w| {
            if let Some(surface) = w.surface() {
                surface.set_input_region(&gtk::cairo::Region::create());
            }
        });
        window.present();
        LABELS.with(|l| l.borrow_mut().push(window));
    }
    SHOWN.with(|s| *s.borrow_mut() = wanted);
}

fn cancel_hide() {
    if let Some(timer) = HIDE_TIMER.with(|t| t.borrow_mut().take()) {
        timer.remove();
    }
}

fn hide_soon() {
    cancel_hide();
    let timer = glib::timeout_add_local_once(HIDE_DELAY, || {
        HIDE_TIMER.with(|t| t.borrow_mut().take());
        LAST.with(|l| *l.borrow_mut() = None);
        hide();
    });
    HIDE_TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

fn hide() {
    cancel_hide();
    SHOWN.with(|s| s.borrow_mut().clear());
    for w in LABELS.with(|l| std::mem::take(&mut *l.borrow_mut())) {
        w.close();
    }
}

/// Whether the focused window is Settings showing a page other than
/// Displays. `rows` are `(id, app_id, title, x, y, w, h, flags)` from
/// `GetWindowsMru`. A bare "Settings" title can't be told apart, so it counts
/// as Displays.
type Row = (u64, String, String, i32, i32, i32, i32, u32);

fn on_other_page(rows: &[Row]) -> bool {
    const FOCUSED: u32 = 1;
    let Some(row) = rows.iter().find(|r| r.7 & FOCUSED != 0) else {
        return false;
    };
    let app = row.1.to_lowercase();
    if !(app.contains("gnome-control-center") || app.contains("org.gnome.settings")) {
        return false;
    }
    let title = &row.2;
    !(title.is_empty()
        || title.contains(&i18n::control_center("Displays"))
        || *title == i18n::control_center("Settings"))
}

fn settings_elsewhere(conn: &gio::DBusConnection, done: impl FnOnce(bool) + 'static) {
    let done = std::cell::Cell::new(Some(done));
    conn.call(
        Some(dbus::COMPOSITOR_BUS_NAME),
        dbus::COMPOSITOR_OBJECT_PATH,
        dbus::COMPOSITOR_INTERFACE,
        "GetWindowsMru",
        None,
        Some(glib::VariantTy::new("(a(tssiiiiu))").unwrap()),
        gio::DBusCallFlags::NONE,
        500,
        gio::Cancellable::NONE,
        move |res| {
            let rows = res
                .ok()
                .and_then(|v| v.get::<(Vec<Row>,)>())
                .map(|(r,)| r)
                .unwrap_or_default();
            if let Some(d) = done.take() {
                d(on_other_page(&rows));
            }
        },
    );
}

/// Switching Settings pages changes its window title: hide the labels when
/// leaving Displays and bring them back on returning.
fn recheck_on_window_changes(conn: &gio::DBusConnection) {
    let c = conn.clone();
    conn.signal_subscribe(
        Some(dbus::COMPOSITOR_BUS_NAME),
        Some(dbus::COMPOSITOR_INTERFACE),
        Some("WindowsChanged"),
        Some(dbus::COMPOSITOR_OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |_, _, _, _, _, _| {
            if LAST.with(|l| l.borrow().is_none()) {
                return;
            }
            settings_elsewhere(&c, |elsewhere| {
                let shown = LABELS.with(|l| !l.borrow().is_empty());
                if elsewhere && shown {
                    hide();
                } else if !elsewhere
                    && !shown
                    && let Some(labels) = LAST.with(|l| l.borrow().clone())
                {
                    show(&labels);
                }
            });
        },
    );
}
