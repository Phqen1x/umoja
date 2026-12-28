//! The laptop's lid.
//!
//! UPower tells when it closes, as it does mutter. display_config.rs then
//! switches the built-in panel off while another monitor is connected
//! (`display_config::sync_lid`). Suspending with no other monitor is
//! logind's business, not ours.

use std::sync::atomic::{AtomicBool, Ordering};

static CLOSED: AtomicBool = AtomicBool::new(false);

pub fn closed() -> bool {
    CLOSED.load(Ordering::SeqCst)
}

#[zbus::proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower",
    gen_blocking = false
)]
trait UPower {
    #[zbus(property)]
    fn lid_is_closed(&self) -> zbus::Result<bool>;
}

/// ACPI's own idea of the lid, there before UPower has answered (it may
/// still be starting when the login screen does).
fn acpi_closed() -> bool {
    std::fs::read_dir("/proc/acpi/button/lid")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("state")).ok())
        .any(|s| s.contains("closed"))
}

fn set(closed: bool) {
    if CLOSED.swap(closed, Ordering::SeqCst) != closed {
        tracing::info!(closed, "lid");
        crate::display_config::lid_changed();
    }
}

/// Follow the lid. Works on the login screen too: it only needs the system bus.
pub fn start() {
    set(acpi_closed());
    crate::session::RUNTIME.spawn(async {
        if let Err(e) = follow().await {
            tracing::warn!(error = %e, "cannot follow the laptop lid");
        }
    });
}

async fn follow() -> zbus::Result<()> {
    use futures_util::StreamExt;
    let conn = zbus::Connection::system().await?;
    let upower = UPowerProxy::new(&conn).await?;
    // The stream starts with the current value.
    let mut changes = upower.receive_lid_is_closed_changed().await;
    while let Some(change) = changes.next().await {
        if let Ok(closed) = change.get().await {
            set(closed);
        }
    }
    Ok(())
}
