//! The lock screen, in-session like gnome-shell's: an `ext-session-lock-v1`
//! surface on every monitor showing the blurred wallpaper and a large
//! clock. A key press or click brings up the unlock prompt, which checks
//! the password with PAM. Users with enrolled fingers can also touch the
//! fingerprint reader, on the clock or at the prompt (see [`fingerprint`]).
//!
//! Triggers: the Quick Settings Lock button, logind's Lock signal
//! (`loginctl lock-session`), and suspend when
//! `org.gnome.desktop.screensaver lock-enabled` /
//! `ubuntu-lock-on-suspend` say so. If the panel restarts while logind's
//! LockedHint is set, it locks again straight away.

mod backdrop;
mod fingerprint;
mod pam;

use crate::login;
use adw::prelude::*;
use gtk::{gdk, glib};
use gtk4 as gtk;
use gtk4_session_lock as session_lock;
use libadwaita as adw;
use std::cell::RefCell;
use std::rc::Rc;
use umoja_common::{gsettings as gs, i18n};

const SCREENSAVER: &str = "org.gnome.desktop.screensaver";
/// How long monitors take to settle after one comes or goes.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(400);

#[derive(Default)]
pub struct Locker {
    instance: RefCell<Option<session_lock::Instance>>,
    windows: RefCell<Vec<(gdk::Monitor, gtk::Window)>>,
    monitors_handler: RefCell<Option<glib::SignalHandlerId>>,
    /// The unlock prompt's widgets, and the monitor whose lock surface has
    /// them.
    ui: RefCell<Option<PromptUi>>,
    prompt_on: RefCell<Option<gdk::Monitor>>,
    fingerprint: RefCell<Option<Rc<fingerprint::Fingerprint>>>,
    /// Holds suspend back until the lock screen is up (login::inhibit_sleep).
    sleep_inhibitor: RefCell<Option<std::os::fd::OwnedFd>>,
    /// Between PrepareForSleep(true) and (false).
    going_to_sleep: std::cell::Cell<bool>,
    /// The compositor has confirmed the lock: every screen shows it.
    confirmed: std::cell::Cell<bool>,
}

#[derive(Clone)]
struct PromptUi {
    stack: gtk::Stack,
    entry: gtk::PasswordEntry,
    message: gtk::Label,
    /// Fingerprint icon + "Touch the fingerprint reader to unlock".
    hint: gtk::Box,
    hint_label: gtk::Label,
    /// The curtain's "Click or press a key to unlock".
    curtain_hint: gtk::Label,
}

thread_local! {
    static LOCKER: Rc<Locker> = Rc::new(Locker::default());
}

pub fn locker() -> Rc<Locker> {
    LOCKER.with(Rc::clone)
}

/// Hook up logind and relock after a panel restart.
pub fn init() {
    login::watch(|signal, params| match signal {
        "Lock" => locker().lock(),
        "Unlock" => locker().unlock(),
        "PrepareForSleep" => {
            let going_down = params.try_child_value(0).and_then(|v| v.get::<bool>()) == Some(true);
            let wanted = gs::get_bool(SCREENSAVER, "lock-enabled", true)
                && gs::get_bool(SCREENSAVER, "ubuntu-lock-on-suspend", true);
            let l = locker();
            l.going_to_sleep.set(going_down);
            if going_down && wanted {
                l.lock();
            }
            if going_down {
                // Let the machine sleep once the lock is on screen (the
                // compositor's "locked", see lock()), or at once when there
                // is nothing to wait for. Never hold it for long.
                if !l.is_locked() || l.confirmed.get() {
                    l.allow_sleep();
                } else {
                    glib::timeout_add_local_once(std::time::Duration::from_secs(2), || {
                        locker().allow_sleep()
                    });
                }
            } else {
                l.hold_sleep();
            }
            // The reader may have been reset over suspend.
            if !going_down && let Some(fp) = locker().fingerprint.borrow().clone() {
                fp.reset();
            }
        }
        _ => {}
    });
    if let Some(conn) = crate::bus::system_bus()
        && let Some(session) = login::session_path(&conn)
        && login::locked_hint(&conn, &session)
    {
        tracing::info!("session was locked when the panel started; locking again");
        locker().lock();
    }
    locker().hold_sleep();
}

impl Locker {
    pub fn is_locked(&self) -> bool {
        self.instance.borrow().is_some()
    }

    pub fn lock(self: &Rc<Self>) {
        if self.is_locked() {
            return;
        }
        if !session_lock::is_supported() {
            tracing::warn!("compositor has no ext-session-lock-v1; cannot lock");
            return;
        }
        let instance = session_lock::Instance::new();
        instance.connect_locked(|_| {
            tracing::info!("screen locked");
            login::set_locked_hint(true);
            let l = locker();
            l.confirmed.set(true);
            if l.going_to_sleep.get() {
                l.allow_sleep();
            }
        });
        instance.connect_failed({
            let weak = Rc::downgrade(self);
            move |_| {
                tracing::warn!("could not lock the screen");
                if let Some(l) = weak.upgrade() {
                    l.teardown();
                }
            }
        });
        if !instance.lock() {
            tracing::warn!("lock request refused");
            return;
        }
        *self.instance.borrow_mut() = Some(instance);
        self.cover_monitors();
        self.ensure_prompt();
        self.start_fingerprint();

        // Monitors plugged in while locked get a lock surface too.
        if let Some(display) = gdk::Display::default() {
            let weak = Rc::downgrade(self);
            let id = display.monitors().connect_items_changed(move |_, _, _, _| {
                if let Some(l) = weak.upgrade() {
                    l.cover_monitors();
                }
                // The prompt may have to move, but not before the other
                // monitors are where they are going to be: a window changed
                // in the middle of that isn't drawn again.
                let weak = weak.clone();
                glib::timeout_add_local_once(SETTLE, move || {
                    if let Some(l) = weak.upgrade() {
                        l.ensure_prompt();
                    }
                });
            });
            *self.monitors_handler.borrow_mut() = Some(id);
        }
    }

    fn cover_monitors(&self) {
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let instance = self.instance.borrow();
        let Some(instance) = instance.as_ref() else {
            return;
        };
        let monitors = display.monitors();
        let listed: Vec<gdk::Monitor> = monitors.iter::<gdk::Monitor>().flatten().collect();
        let mut windows = self.windows.borrow_mut();
        windows.retain(|(m, w)| {
            // A monitor that has just left the list may not be invalid yet.
            let alive = m.is_valid() && listed.contains(m);
            if !alive {
                w.destroy();
            }
            alive
        });
        for monitor in listed {
            if windows.iter().any(|(m, _)| *m == monitor) {
                continue;
            }
            let window = lock_window();
            instance.assign_window_to_monitor(&window, &monitor);
            window.present();
            windows.push((monitor, window));
        }
    }

    /// The unlock prompt goes on the primary monitor, as in gnome-shell; the
    /// others just show the curtain. When its monitor goes (unplugged, or a
    /// laptop panel whose lid was closed) another gets it, or there would be
    /// nowhere to type the password.
    fn ensure_prompt(&self) {
        let windows = self.windows.borrow();
        if windows.iter().any(|(m, _)| Some(m) == self.prompt_on.borrow().as_ref()) {
            return;
        }
        let primary = umoja_common::monitors::primary();
        if let Some((monitor, window)) =
            windows.iter().find(|(m, _)| Some(m) == primary.as_ref()).or(windows.first())
        {
            self.put_prompt(monitor, window);
        }
    }

    /// Put the unlock prompt in this lock window, with what the last one had.
    fn put_prompt(&self, monitor: &gdk::Monitor, window: &gtk::Window) {
        let ui = add_prompt(window);
        if let Some(old) = self.ui.borrow_mut().replace(ui.clone()) {
            // Fingerprint hints come only when the reader's state changes.
            ui.hint_label.set_label(&old.hint_label.label());
            ui.hint.set_visible(old.hint.get_visible());
            ui.curtain_hint.set_label(&old.curtain_hint.label());
            ui.entry.set_text(&old.entry.text());
        }
        *self.prompt_on.borrow_mut() = Some(monitor.clone());
    }

    /// A key or click in a lock window: show the prompt there, bringing it
    /// from another monitor if need be, as that is where the keyboard is.
    /// True if it wasn't showing.
    fn lift_curtain(&self, window: &gtk::Window) -> bool {
        let windows = self.windows.borrow();
        let Some((monitor, _)) = windows.iter().find(|(_, w)| w == window) else {
            return false;
        };
        let before = self.prompt_on.borrow().clone();
        if before.as_ref() != Some(monitor) {
            // Not while a password is being checked.
            if self.ui.borrow().as_ref().is_some_and(|ui| !ui.entry.get_sensitive()) {
                return false;
            }
            self.put_prompt(monitor, window);
            if let Some((_, old)) = windows.iter().find(|(m, _)| Some(m) == before.as_ref()) {
                show_curtain(old);
            }
        }
        let Some(ui) = self.ui.borrow().clone() else {
            return false;
        };
        if ui.stack.visible_child_name().as_deref() == Some("prompt") {
            return false;
        }
        ui.stack.set_visible_child_name("prompt");
        ui.entry.grab_focus();
        self.rearm_fingerprint();
        true
    }

    fn start_fingerprint(&self) {
        let fp = fingerprint::Fingerprint::new(fingerprint::Callbacks {
            hint: Box::new(|text| {
                if let Some(ui) = locker().ui.borrow().clone() {
                    ui.hint_label.set_label(text.as_deref().unwrap_or(""));
                    ui.hint.set_visible(text.is_some());
                    // On the curtain too: a finger works from there.
                    ui.curtain_hint.set_label(&if text.is_some() {
                        i18n::umoja("Touch the fingerprint reader, click or press a key to unlock")
                    } else {
                        i18n::shell("Click or press a key to unlock")
                    });
                }
            }),
            error: Box::new(|text| {
                if let Some(ui) = locker().ui.borrow().clone() {
                    // Show it even if the touch came while on the clock.
                    if ui.stack.visible_child_name().as_deref() != Some("prompt") {
                        ui.stack.set_visible_child_name("prompt");
                        ui.entry.grab_focus();
                    }
                    ui.message.set_label(&text);
                }
            }),
            matched: Box::new(|| locker().unlock()),
        });
        fp.start();
        *self.fingerprint.borrow_mut() = Some(fp);
    }

    /// The curtain was lifted: let the reader listen again if it gave up.
    fn rearm_fingerprint(&self) {
        if let Some(fp) = self.fingerprint.borrow().clone() {
            fp.rearm();
        }
    }

    pub fn unlock(&self) {
        let Some(instance) = self.instance.borrow_mut().take() else {
            return;
        };
        instance.unlock();
        self.teardown();
        login::set_locked_hint(false);
        tracing::info!("screen unlocked");
    }

    /// Take the sleep inhibitor (at start and after each resume).
    fn hold_sleep(&self) {
        if self.sleep_inhibitor.borrow().is_none() {
            *self.sleep_inhibitor.borrow_mut() = login::inhibit_sleep();
        }
    }

    /// Close the sleep inhibitor: logind carries on suspending.
    fn allow_sleep(&self) {
        self.sleep_inhibitor.borrow_mut().take();
    }

    fn teardown(&self) {
        self.confirmed.set(false);
        self.instance.borrow_mut().take();
        if let Some(fp) = self.fingerprint.borrow_mut().take() {
            fp.stop();
        }
        self.ui.borrow_mut().take();
        self.prompt_on.borrow_mut().take();
        if let (Some(id), Some(display)) = (
            self.monitors_handler.borrow_mut().take(),
            gdk::Display::default(),
        ) {
            display.monitors().disconnect(id);
        }
        for (_, w) in self.windows.borrow_mut().drain(..) {
            w.destroy();
        }
    }
}

fn lock_window() -> gtk::Window {
    let window = gtk::Window::builder().css_classes(["umoja-lock"]).build();
    show_curtain(&window);

    // Any key or click lifts the curtain; the key that did it is typed
    // into the password field rather than lost.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let window = window.downgrade();
        move |_, key, _, _| {
            let Some(window) = window.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let lifted = locker().lift_curtain(&window);
            let Some(ui) = locker().ui.borrow().clone() else {
                return glib::Propagation::Proceed;
            };
            if !lifted {
                if key == gdk::Key::Escape {
                    ui.entry.set_text("");
                    ui.stack.set_visible_child_name("clock");
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            if let Some(c) = key.to_unicode().filter(|c| !c.is_control()) {
                ui.entry.set_text(&format!("{}{c}", ui.entry.text()));
                ui.entry.set_position(-1);
            }
            glib::Propagation::Stop
        }
    });
    window.add_controller(keys);
    let click = gtk::GestureClick::new();
    click.connect_pressed({
        let window = window.downgrade();
        move |_, _, _, _| {
            if let Some(window) = window.upgrade() {
                locker().lift_curtain(&window);
            }
        }
    });
    window.add_controller(click);
    window
}

/// Fill a lock window with the wallpaper and the clock.
fn show_curtain(window: &gtk::Window) -> (gtk::Stack, gtk::Label) {
    let overlay = gtk::Overlay::new();
    let backdrop = backdrop::Backdrop::new(36.0);
    let wallpaper =
        gs::wallpaper_path(gs::prefers_dark()).map(|p| p.to_string_lossy().into_owned());
    backdrop.set_wallpaper(wallpaper.as_deref());
    overlay.set_child(Some(&backdrop));

    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::SlideUp)
        .transition_duration(250)
        .build();
    let (curtain, curtain_hint) = clock();
    stack.add_named(&curtain, Some("clock"));
    overlay.add_overlay(&stack);
    window.set_child(Some(&overlay));
    (stack, curtain_hint)
}

/// Give a lock window the unlock prompt, behind the clock.
fn add_prompt(window: &gtk::Window) -> PromptUi {
    let (stack, curtain_hint) = show_curtain(window);
    let (prompt, entry, message, (hint, hint_label)) = prompt();
    stack.add_named(&prompt, Some("prompt"));
    PromptUi {
        stack,
        entry,
        message,
        hint,
        hint_label,
        curtain_hint,
    }
}

/// Big time and date, gnome-shell's lock screen "curtain".
fn clock() -> (gtk::Box, gtk::Label) {
    let b = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["lock-clock"])
        .build();
    let time = gtk::Label::builder().css_classes(["lock-time"]).build();
    let date = gtk::Label::builder().css_classes(["lock-date"]).build();
    b.append(&time);
    b.append(&date);
    let hint = gtk::Label::builder()
        .label(i18n::shell("Click or press a key to unlock"))
        .css_classes(["lock-hint"])
        .build();
    b.append(&hint);
    let hint_out = hint.clone();

    let update = move || {
        let Ok(now) = glib::DateTime::now_local() else {
            return;
        };
        let twelve = umoja_common::clock::twelve_hour();
        let t = now.format(if twelve { "%l:%M" } else { "%H:%M" });
        if let Ok(t) = t {
            time.set_label(t.trim());
        }
        if let Ok(d) = now.format("%A %B %-e") {
            date.set_label(&d);
        }
    };
    update();
    let weak = b.downgrade();
    glib::timeout_add_seconds_local(1, move || {
        if weak.upgrade().is_none() {
            return glib::ControlFlow::Break;
        }
        update();
        glib::ControlFlow::Continue
    });
    (b, hint_out)
}

/// Avatar, name, password field, fingerprint hint and message line.
fn prompt() -> (
    gtk::Box,
    gtk::PasswordEntry,
    gtk::Label,
    (gtk::Box, gtk::Label),
) {
    let user = glib::user_name().to_string_lossy().into_owned();
    let real = glib::real_name().to_string_lossy().into_owned();
    let name = if real.is_empty() || real == "Unknown" {
        user.clone()
    } else {
        real
    };

    let b = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .width_request(320)
        .css_classes(["lock-prompt"])
        .build();
    let avatar = adw::Avatar::new(128, Some(&name), true);
    let icon = format!("/var/lib/AccountsService/icons/{user}");
    if let Ok(tex) = gdk::Texture::from_filename(&icon) {
        avatar.set_custom_image(Some(&tex));
    }
    b.append(&avatar);
    b.append(
        &gtk::Label::builder()
            .label(&name)
            .css_classes(["lock-name"])
            .build(),
    );
    let entry = gtk::PasswordEntry::builder()
        .placeholder_text(i18n::shell("Password"))
        .show_peek_icon(true)
        .css_classes(["lock-entry"])
        .build();
    b.append(&entry);
    // "Touch the fingerprint reader to unlock" while the reader listens.
    let hint_label = gtk::Label::builder().wrap(true).build();
    let hint = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::Center)
        .css_classes(["lock-fingerprint-hint"])
        .visible(false)
        .build();
    hint.append(&gtk::Image::from_icon_name(umoja_common::fprint::ICON));
    hint.append(&hint_label);
    b.append(&hint);
    let message = gtk::Label::builder()
        .css_classes(["lock-message"])
        .wrap(true)
        .build();
    b.append(&message);
    let message_out = message.clone();

    entry.connect_activate(move |e| {
        let password = e.text().to_string();
        if password.is_empty() {
            return;
        }
        e.set_sensitive(false);
        message.set_label("");
        let (e, message, user) = (e.clone(), message.clone(), user.clone());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || pam::authenticate(&user, &password))
                .await
                .unwrap_or_else(|_| Err("authentication thread failed".into()));
            e.set_sensitive(true);
            e.set_text("");
            match result {
                Ok(()) => locker().unlock(),
                Err(err) => {
                    tracing::info!(error = err, "unlock failed");
                    message.set_label(&i18n::shell("Sorry, that didn’t work. Please try again."));
                    e.grab_focus();
                }
            }
        });
    });
    (b, entry, message_out, (hint, hint_label))
}
