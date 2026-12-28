//! `org.gnome.Shell.ShowMonitorLabels` / `HideMonitorLabels`: the big number
//! GNOME shows in the corner of every screen while Settings > Displays is
//! open, so you can tell which screen is which. Settings sends connector ->
//! label; labels go away when it hides them or drops off the bus.

use std::cell::RefCell;
use std::collections::HashMap;

use gio::prelude::*;
use gtk4 as gtk;
use gtk::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use umoja_common::{blur, monitors};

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

thread_local! {
    static LABELS: RefCell<Vec<gtk::Window>> = const { RefCell::new(Vec::new()) };
    static OWNER: RefCell<Option<(String, Box<dyn FnOnce()>)>> = const { RefCell::new(None) };
}

pub fn own_name() {
    let on_bus = |conn: gio::DBusConnection, _: &str| {
        let info = gio::DBusNodeInfo::for_xml(XML).expect("valid XML");
        let iface = info.lookup_interface("org.gnome.Shell").expect("interface");
        let watch_conn = conn.clone();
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
                    show(&labels);
                    if let Some(sender) = sender {
                        watch_sender(&watch_conn, sender);
                    }
                }
                "HideMonitorLabels" => {
                    invocation.return_value(None);
                    hide();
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
            |_, _| hide(),
        );
        // gio doesn't export the id's type by name, so keep how to undo it.
        *o = Some((sender.to_string(), Box::new(move || gio::bus_unwatch_name(id))));
    });
}

fn show(labels: &HashMap<String, String>) {
    hide();
    let Some(app) = gio::Application::default().and_then(|a| a.downcast::<gtk::Application>().ok())
    else {
        return;
    };
    for (connector, text) in labels {
        let Some(monitor) = monitors::by_connector(connector) else {
            continue;
        };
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
        window.set_monitor(&monitor);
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
}

fn hide() {
    for w in LABELS.with(|l| std::mem::take(&mut *l.borrow_mut())) {
        w.close();
    }
}
