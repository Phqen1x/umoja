//! `org.gnome.Mutter.DisplayConfig` for gnome-control-center's Displays panel.
//!
//! Settings › Displays talks to this D-Bus API on GNOME. Implementing it here
//! means the stock panel works unchanged under Umoja: it lists monitors and
//! modes, offers the same fractional scales as mutter (100%–400% in 25%
//! steps), and applies arrangement, scale, rotation and refresh rate.
//!
//! Applying writes Mir's `~/.config/umoja-mir.display` (Mir reloads it live)
//! and, for persistent changes, GNOME's `~/.config/monitors.xml`, so the
//! layout carries over between the Umoja and GNOME sessions.

use crate::outputs::{self, MonitorConfig};
use crate::tiling::Rect;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_int};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use tokio::sync::Notify;
use umoja_common::hidpi;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{fdo, interface};

pub const BUS_NAME: &str = "org.gnome.Mutter.DisplayConfig";
pub const OBJECT_PATH: &str = "/org/gnome/Mutter/DisplayConfig";

#[derive(Debug, Clone, PartialEq)]
pub struct OutputState {
    pub name: String,
    /// Logical extents (already divided by scale), as Mir reports them.
    pub rect: Rect,
    pub scale: f64,
    pub refresh: f64,
    pub width_mm: u32,
    pub height_mm: u32,
    /// Degrees clockwise: 0, 90, 180, 270.
    pub orientation: u32,
}

impl OutputState {
    fn pixel_size(&self) -> (u32, u32) {
        let w = (self.rect.w as f64 * self.scale).round() as u32;
        let h = (self.rect.h as f64 * self.scale).round() as u32;
        if self.orientation == 90 || self.orientation == 270 {
            (h, w)
        } else {
            (w, h)
        }
    }
}

static OUTPUTS: LazyLock<Mutex<BTreeMap<i32, OutputState>>> = LazyLock::new(Default::default);
static SERIAL: AtomicU32 = AtomicU32::new(1);
static CHANGED: LazyLock<Notify> = LazyLock::new(Notify::new);
/// The primary picked in Settings › Displays this session, with the set of
/// outputs it was picked for (a hotplug falls back to monitors.xml).
static CHOSEN_PRIMARY: Mutex<Option<(Vec<String>, String)>> = Mutex::new(None);
/// Output id of the primary monitor, or -1; read by the window manager.
static PRIMARY_ID: AtomicI32 = AtomicI32::new(-1);

pub fn output_updated(id: i32, state: OutputState) {
    let mut map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    if map.get(&id) != Some(&state) {
        map.insert(id, state);
        drop(map);
        changed();
    }
}

pub fn output_removed(id: i32) {
    if OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
        .is_some()
    {
        changed();
    }
}

fn changed() {
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let chosen = CHOSEN_PRIMARY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let stored = |names: &[String]| outputs::stored_primary(names);
    let id = primary_id(&map, chosen.as_ref(), stored).unwrap_or(-1);
    let old = PRIMARY_ID.swap(id, Ordering::SeqCst);
    if old != id {
        tracing::info!(
            primary = map.get(&id).map(|o| o.name.as_str()).unwrap_or("none"),
            "primary monitor"
        );
        // With workspaces only on the primary, windows on the new primary
        // join workspaces and those on the old one go on all of them, as
        // in mutter. Off this thread: output changes come from Mir's window
        // manager callbacks, under the lock the re-check takes.
        if old != -1 {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                crate::shell::workspace_settings_changed();
            });
        }
    }
    SERIAL.fetch_add(1, Ordering::SeqCst);
    CHANGED.notify_one();
}

type Props = HashMap<String, OwnedValue>;
type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
type Monitor = (MonitorSpec, Vec<Mode>, Props);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, Props);
type MonitorAssignment = (String, String, Props);
type LogicalMonitorConfig = (i32, i32, f64, u32, bool, Vec<MonitorAssignment>);

fn prop<'a>(v: impl Into<Value<'a>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("plain values convert")
}

pub fn mode_id(w: u32, h: u32, rate: f64) -> String {
    format!("{w}x{h}@{rate:.3}")
}

pub fn parse_mode_id(id: &str) -> Option<(u32, u32, f64)> {
    let (size, rate) = id.split_once('@')?;
    let (w, h) = size.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?, rate.parse().ok()?))
}

/// Mutter transform enum <-> Mir orientation.
fn transform_of(degrees: u32) -> u32 {
    match degrees {
        90 => 1,
        180 => 2,
        270 => 3,
        _ => 0,
    }
}

fn rotation_of(transform: u32) -> &'static str {
    match transform {
        1 => "left",
        2 => "inverted",
        3 => "right",
        _ => "normal",
    }
}

/// Modes the kernel advertises for a connector (sysfs lists "WxH" lines).
fn kernel_modes(connector: &str) -> Vec<(u32, u32)> {
    let mut sizes = Vec::new();
    for (w, h, _) in kernel_mode_rates(connector) {
        if !sizes.contains(&(w, h)) {
            sizes.push((w, h));
        }
    }
    sizes
}

/// Mir names connectors by DRM type ("DisplayPort-1"), sysfs by the kernel's
/// short name ("DP-1").
fn kernel_connector_name(mir: &str) -> String {
    for (long, short) in [
        ("DisplayPort-", "DP-"),
        ("S-Video-", "SVIDEO-"),
        ("9-pin DIN-", "DIN-"),
    ] {
        if let Some(n) = mir.strip_prefix(long) {
            return format!("{short}{n}");
        }
    }
    mir.to_string()
}

fn same_kernel_connector(sysfs: &str, mir: &str) -> bool {
    sysfs == mir || sysfs == kernel_connector_name(mir)
}

/// Every mode of a connector with its refresh rate, preferred first. The
/// rates come from the DRM connector (sysfs only has sizes); without access
/// to it each size is listed once at 60 Hz.
fn kernel_mode_rates(connector: &str) -> Vec<(u32, u32, f64)> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some((card, conn)) = name.split_once('-') else {
            continue;
        };
        if !same_kernel_connector(conn, connector) {
            continue;
        }
        // Hybrid laptops have the same port name on both GPUs (DP-1 on the
        // Intel and the NVIDIA card); only the connected one is the screen.
        if std::fs::read_to_string(e.path().join("status"))
            .is_ok_and(|s| s.trim() == "disconnected")
        {
            continue;
        }
        let id = std::fs::read_to_string(e.path().join("connector_id"))
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok());
        if let Some(modes) = id.and_then(|id| drm_modes(card, id))
            && !modes.is_empty()
        {
            return modes;
        }
        let mut modes = Vec::new();
        if let Ok(text) = std::fs::read_to_string(e.path().join("modes")) {
            for line in text.lines() {
                if let Some((w, h)) = line.trim().trim_end_matches('i').split_once('x')
                    && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
                    && !modes.iter().any(|m: &(u32, u32, f64)| (m.0, m.1) == (w, h))
                {
                    modes.push((w, h, 60.0));
                }
            }
        }
        return modes;
    }
    Vec::new()
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_FLAG_INTERLACE: u32 = 1 << 4;
const DRM_MODE_FLAG_DBLSCAN: u32 = 1 << 5;

/// DRM_IOCTL_MODE_GETCONNECTOR = _IOWR('d', 0xA7, struct drm_mode_get_connector).
fn getconnector_request() -> libc::c_ulong {
    let size = std::mem::size_of::<DrmGetConnector>() as libc::c_ulong;
    (3 << 30) | (size << 16) | ((b'd' as libc::c_ulong) << 8) | 0xA7
}

fn mode_rate(m: &DrmModeInfo) -> f64 {
    let (h, v) = (m.htotal as f64, m.vtotal as f64);
    if h == 0.0 || v == 0.0 {
        return m.vrefresh as f64;
    }
    let mut rate = m.clock as f64 * 1000.0 / (h * v);
    if m.flags & DRM_MODE_FLAG_INTERLACE != 0 {
        rate *= 2.0;
    }
    if m.flags & DRM_MODE_FLAG_DBLSCAN != 0 {
        rate /= 2.0;
    }
    if m.vscan > 1 {
        rate /= m.vscan as f64;
    }
    rate
}

/// The connector's modes straight from the kernel, read-only (no DRM master
/// needed). Preferred mode first, then largest and fastest.
fn drm_modes(card: &str, connector_id: u32) -> Option<Vec<(u32, u32, f64)>> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/dev/dri/{card}"))
        .inspect_err(|e| tracing::warn!(card, error = %e, "cannot open DRM node for mode rates"))
        .ok()?;
    let fd = file.as_raw_fd();
    let req = getconnector_request();
    let mut arg = DrmGetConnector {
        connector_id,
        ..Default::default()
    };
    // First call asks for the count, the second fills the list. The mode
    // list can change between the two (hotplug), so retry once.
    for _ in 0..2 {
        arg.count_modes = 0;
        arg.modes_ptr = 0;
        arg.count_props = 0;
        arg.count_encoders = 0;
        arg.props_ptr = 0;
        arg.prop_values_ptr = 0;
        arg.encoders_ptr = 0;
        // SAFETY: arg is a valid drm_mode_get_connector for this ioctl.
        if unsafe { libc::ioctl(fd, req, &mut arg) } != 0 {
            tracing::warn!(card, connector_id, error = %std::io::Error::last_os_error(), "GETCONNECTOR failed");
            return None;
        }
        let n = arg.count_modes as usize;
        let mut list = vec![DrmModeInfo::default(); n.max(1)];
        // The first call left the property and encoder counts filled in; with
        // null pointers the kernel would try to copy them out (EFAULT).
        arg.count_props = 0;
        arg.count_encoders = 0;
        arg.props_ptr = 0;
        arg.prop_values_ptr = 0;
        arg.encoders_ptr = 0;
        arg.modes_ptr = list.as_mut_ptr() as u64;
        arg.count_modes = n as u32;
        // SAFETY: modes_ptr points to room for count_modes mode infos.
        if unsafe { libc::ioctl(fd, req, &mut arg) } != 0 {
            return None;
        }
        if arg.count_modes as usize > n {
            continue;
        }
        list.truncate(arg.count_modes as usize);
        let mut out: Vec<(bool, u32, u32, f64)> = Vec::new();
        for m in &list {
            if m.flags & DRM_MODE_FLAG_INTERLACE != 0 {
                continue;
            }
            let (w, h) = (m.hdisplay as u32, m.vdisplay as u32);
            let rate = mode_rate(m);
            if !out.iter().any(|o| (o.1, o.2) == (w, h) && (o.3 - rate).abs() < 0.01) {
                out.push((m.kind & DRM_MODE_TYPE_PREFERRED != 0, w, h, rate));
            }
        }
        // Preferred first, then the kernel's order (already by size).
        out.sort_by_key(|o| !o.0);
        return Some(out.into_iter().map(|o| (o.1, o.2, o.3)).collect());
    }
    None
}

/// Bumped on every monitor change (input capture zones follow it).
pub fn layout_serial() -> u32 {
    SERIAL.load(Ordering::SeqCst)
}

/// The connected outputs, by output id (screen casts pick monitors by name).
pub fn outputs() -> BTreeMap<i32, OutputState> {
    OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The primary monitor's output id, or -1 with no outputs.
pub fn primary_output_id() -> i32 {
    PRIMARY_ID.load(Ordering::SeqCst)
}

/// The primary monitor's name, for the X11 primary output (Mir patch 3035);
/// exported by build.rs's linker flags. Games start on that output and offer
/// its resolutions. Writes a NUL-terminated name and returns 1, or returns 0
/// when there is none, or it doesn't fit.
///
/// # Safety
/// `name` must point to `size` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mir_primary_output_hook(name: *mut c_char, size: usize) -> c_int {
    let primary = std::panic::catch_unwind(|| {
        let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&primary_output_id()).map(|o| o.name.clone())
    });
    let Ok(Some(primary)) = primary else { return 0 };
    if name.is_null() || primary.is_empty() || primary.len() >= size {
        return 0;
    }
    // SAFETY: the caller gives `size` bytes, and the name and its NUL fit.
    unsafe {
        std::ptr::copy_nonoverlapping(primary.as_ptr(), name.cast::<u8>(), primary.len());
        name.add(primary.len()).write(0);
    }
    1
}

fn connected_names(map: &BTreeMap<i32, OutputState>) -> Vec<String> {
    let mut names: Vec<String> = map.values().map(|o| o.name.clone()).collect();
    names.sort_unstable();
    names
}

/// Pick the primary as mutter does: the one chosen in Settings for these
/// outputs, else the one stored in monitors.xml for them, else the built-in
/// panel, else the monitor at the origin.
fn primary_id(
    map: &BTreeMap<i32, OutputState>,
    chosen: Option<&(Vec<String>, String)>,
    stored: impl FnOnce(&[String]) -> Option<String>,
) -> Option<i32> {
    let names = connected_names(map);
    let by_name = |name: &str| {
        map.iter()
            .find(|(_, o)| o.name == name)
            .map(|(id, _)| *id)
    };
    chosen
        .filter(|(set, _)| *set == names)
        .and_then(|(_, name)| by_name(name))
        .or_else(|| stored(&names).and_then(|n| by_name(&n)))
        .or_else(|| {
            map.iter()
                .find(|(_, o)| hidpi::is_builtin_connector(&o.name))
                .map(|(id, _)| *id)
        })
        .or_else(|| {
            map.iter()
                .find(|(_, o)| {
                    o.rect.x <= 0 && o.rect.y <= 0 && o.rect.right() > 0 && o.rect.bottom() > 0
                })
                .map(|(id, _)| *id)
        })
        .or_else(|| map.keys().next().copied())
}

fn current_state() -> (u32, Vec<Monitor>, Vec<LogicalMonitor>, Props) {
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let primary = Some(primary_output_id()).filter(|id| map.contains_key(id));
    let mut monitors = Vec::new();
    let mut logical = Vec::new();
    for (id, o) in &map {
        let spec: MonitorSpec = (
            outputs::gnome_connector(&o.name),
            "unknown".into(),
            o.name.clone(),
            "unknown".into(),
        );
        let (cw, ch) = o.pixel_size();
        let builtin = hidpi::is_builtin_connector(&o.name);
        let mut listed = kernel_mode_rates(&o.name);
        // The mode on screen: this size at the nearest listed rate, or
        // exactly what Mir reports when the kernel doesn't list it.
        let cur = listed
            .iter()
            .enumerate()
            .filter(|(_, m)| (m.0, m.1) == (cw, ch))
            .min_by(|a, b| {
                (a.1.2 - o.refresh)
                    .abs()
                    .total_cmp(&(b.1.2 - o.refresh).abs())
            })
            .map(|(i, _)| i);
        match cur {
            Some(i) => listed[i].2 = o.refresh,
            None => listed.insert(0, (cw, ch, o.refresh)),
        }
        let cur = cur.unwrap_or(0);
        let modes: Vec<Mode> = listed
            .iter()
            .enumerate()
            .map(|(i, &(w, h, rate))| {
                let mut props = Props::new();
                props.insert("is-current".into(), prop(i == cur));
                // The kernel lists the preferred mode first.
                props.insert("is-preferred".into(), prop(i == 0));
                (
                    mode_id(w, h, rate),
                    w as i32,
                    h as i32,
                    rate,
                    hidpi::preferred_scale(w, h, o.width_mm, o.height_mm, builtin),
                    hidpi::supported_scales(w, h),
                    props,
                )
            })
            .collect();
        let mut mprops = Props::new();
        mprops.insert("is-builtin".into(), prop(builtin));
        mprops.insert(
            "display-name".into(),
            prop(if builtin {
                "Built-in display".to_string()
            } else {
                o.name.clone()
            }),
        );
        mprops.insert("width-mm".into(), prop(o.width_mm as i32));
        mprops.insert("height-mm".into(), prop(o.height_mm as i32));
        monitors.push((spec.clone(), modes, mprops));
        logical.push((
            o.rect.x,
            o.rect.y,
            o.scale,
            transform_of(o.orientation),
            Some(*id) == primary,
            vec![spec],
            Props::new(),
        ));
    }
    let mut props = Props::new();
    props.insert("layout-mode".into(), prop(1u32)); // logical
    props.insert("supports-changing-layout-mode".into(), prop(false));
    props.insert("global-scale-required".into(), prop(false));
    props.insert("legacy-ui-scaling-factor".into(), prop(1i32));
    (SERIAL.load(Ordering::SeqCst), monitors, logical, props)
}

/// Turn an ApplyMonitorsConfig request into per-output configs.
pub fn configs_from_request(logical: &[LogicalMonitorConfig]) -> fdo::Result<Vec<MonitorConfig>> {
    let mut out = Vec::new();
    for (x, y, scale, transform, primary, monitors) in logical {
        if !(hidpi::MIN_SCALE..=hidpi::MAX_SCALE).contains(scale) {
            return Err(fdo::Error::InvalidArgs(format!(
                "scale {scale} out of range"
            )));
        }
        for (connector, mode, _) in monitors {
            let (width, height, rate) = parse_mode_id(mode)
                .ok_or_else(|| fdo::Error::InvalidArgs(format!("bad mode id {mode}")))?;
            if !hidpi::supported_scales(width, height)
                .iter()
                .any(|s| (s - scale).abs() < 0.01)
            {
                return Err(fdo::Error::InvalidArgs(format!(
                    "scale {scale} not supported for {mode}"
                )));
            }
            out.push(MonitorConfig {
                connector: outputs::mir_connector(connector),
                x: *x,
                y: *y,
                scale: *scale,
                width,
                height,
                rate,
                rotation: rotation_of(*transform),
                primary: *primary,
                enabled: true,
            });
        }
    }
    if out.is_empty() {
        return Err(fdo::Error::InvalidArgs("no monitors enabled".into()));
    }
    // Monitors left out of the request are switched off, as in mutter.
    let known: Vec<String> = OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .map(|o| o.name.clone())
        .collect();
    for name in known {
        if !out.iter().any(|c| c.connector == name) {
            out.push(MonitorConfig {
                connector: name,
                enabled: false,
                ..Default::default()
            });
        }
    }
    Ok(out)
}

/// Connectors the `default` layout of a `.display` file configures, and
/// whether each is switched on. Only reads the shape umoja-mir writes
/// (outputs at six spaces under a card, their keys at eight).
fn default_layout_outputs(yaml: &str) -> Option<Vec<(String, bool)>> {
    let mut lines = yaml.lines().skip_while(|l| l.trim_end() != "  default:");
    lines.next()?;
    let mut names: Vec<(String, bool)> = Vec::new();
    for l in lines {
        if l.starts_with("  ") && !l.starts_with("   ") {
            break; // next layout
        }
        if let Some(rest) = l.strip_prefix("      ")
            && !rest.starts_with(' ')
            && let Some(name) = rest.trim_end().strip_suffix(':')
        {
            names.push((name.to_string(), true));
        } else if l.trim() == "state: disabled"
            && let Some(last) = names.last_mut()
        {
            last.1 = false;
        }
    }
    Some(names)
}

/// When a monitor the saved layout doesn't know about is connected (a new
/// monitor, or one on a second GPU), Mir leaves it at 0,0 on top of the
/// others, which looks like mirroring. Like mutter, put new monitors to the
/// right of the known ones and keep everything else where it is.
fn place_new_outputs(
    map: &BTreeMap<i32, OutputState>,
    listed: &[(String, bool)],
) -> Option<Vec<MonitorConfig>> {
    let is_listed = |name: &str| listed.iter().any(|(n, _)| n == name);
    let (known, new): (Vec<&OutputState>, Vec<&OutputState>) =
        map.values().partition(|o| is_listed(&o.name));
    if new.is_empty() {
        return None;
    }
    let config = |o: &OutputState, x: i32, y: i32| {
        let (width, height) = o.pixel_size();
        MonitorConfig {
            connector: o.name.clone(),
            x,
            y,
            scale: o.scale,
            width,
            height,
            rate: o.refresh,
            rotation: rotation_of(transform_of(o.orientation)),
            primary: false,
            enabled: true,
        }
    };
    let mut out: Vec<MonitorConfig> = known.iter().map(|o| config(o, o.rect.x, o.rect.y)).collect();
    let mut right = known.iter().map(|o| o.rect.x + o.rect.w).max().unwrap_or(0);
    let top = known.iter().map(|o| o.rect.y).min().unwrap_or(0);
    for o in new {
        out.push(config(o, right, top));
        right += o.rect.w;
    }
    // Keep monitors the file switched off switched off.
    for (name, enabled) in listed {
        if !enabled && !out.iter().any(|c| &c.connector == name) {
            out.push(MonitorConfig {
                connector: name.clone(),
                enabled: false,
                ..Default::default()
            });
        }
    }
    Some(out)
}

/// Rewrite the `.display` file if a connected monitor is missing from it.
/// Mir reloads the file and moves the monitor. No file means Mir's own
/// side-by-side default is already in charge.
fn ensure_new_outputs_placed(display_file: &str) {
    let path = outputs::config_dir().join(display_file);
    let Ok(yaml) = std::fs::read_to_string(&path) else {
        return;
    };
    let Some(listed) = default_layout_outputs(&yaml) else {
        return;
    };
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(configs) = place_new_outputs(&map, &listed) else {
        return;
    };
    match std::fs::write(&path, outputs::render_display_yaml(std::slice::from_ref(&configs))) {
        Ok(()) => tracing::info!(
            outputs = ?configs.iter().map(|c| (&c.connector, c.x, c.y)).collect::<Vec<_>>(),
            "placed new monitors to the right of the saved layout"
        ),
        Err(e) => tracing::warn!(error = %e, "could not update display config"),
    }
}

/// The login screen's arrangement: every screen side by side, top-aligned,
/// built-in panel first, at the scales Mir already uses. `None` when they
/// already are (or there is only one).
fn greeter_layout(map: &BTreeMap<i32, OutputState>) -> Option<Vec<MonitorConfig>> {
    if map.len() < 2 {
        return None;
    }
    let mut outs: Vec<&OutputState> = map.values().collect();
    outs.sort_by(|a, b| {
        hidpi::is_builtin_connector(&b.name)
            .cmp(&hidpi::is_builtin_connector(&a.name))
            .then(a.name.cmp(&b.name))
    });
    let mut x = 0;
    let mut in_place = true;
    let mut configs = Vec::new();
    for o in outs {
        in_place &= o.rect.x == x && o.rect.y == 0;
        let (width, height) = o.pixel_size();
        configs.push(MonitorConfig {
            connector: o.name.clone(),
            x,
            y: 0,
            scale: o.scale,
            width,
            height,
            rate: o.refresh,
            rotation: rotation_of(transform_of(o.orientation)),
            primary: false,
            enabled: true,
        });
        x += o.rect.w;
    }
    (!in_place).then_some(configs)
}

/// Whether the greeter's arrangement is in place: Mir has reported at least
/// `expected` screens and they already sit side by side.
pub fn greeter_layout_settled(expected: usize) -> bool {
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    !map.is_empty() && map.len() >= expected && greeter_layout(&map).is_none()
}

/// On the login screen, put the screens side by side, as GDM does (Mir's
/// own default mirrors them, so a wide monitor showed the laptop-sized
/// login screen in its corner). Uses the names Mir reports, which only it
/// knows (ports are numbered per card: "DisplayPort-1-1").
pub fn start_greeter(display_file: &'static str) {
    crate::session::RUNTIME.spawn(async move {
        loop {
            CHANGED.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(configs) = greeter_layout(&map) else {
                continue;
            };
            let path = outputs::config_dir().join(display_file);
            match std::fs::write(&path, outputs::render_display_yaml(std::slice::from_ref(&configs))) {
                Ok(()) => tracing::info!(
                    outputs = ?configs.iter().map(|c| (&c.connector, c.x)).collect::<Vec<_>>(),
                    "greeter: screens side by side"
                ),
                Err(e) => tracing::warn!(error = %e, "greeter: could not write display layout"),
            }
        }
    });
}

pub struct DisplayConfig {
    display_file: &'static str,
}

#[interface(name = "org.gnome.Mutter.DisplayConfig")]
impl DisplayConfig {
    async fn get_current_state(&self) -> (u32, Vec<Monitor>, Vec<LogicalMonitor>, Props) {
        current_state()
    }

    /// method: 0 verify, 1 temporary, 2 persistent.
    async fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: Vec<LogicalMonitorConfig>,
        _properties: Props,
    ) -> fdo::Result<()> {
        if serial != SERIAL.load(Ordering::SeqCst) {
            return Err(fdo::Error::AccessDenied(
                "The requested configuration is based on stale information".into(),
            ));
        }
        let configs = configs_from_request(&logical_monitors)?;
        if method == 0 {
            return Ok(());
        }
        let dir = outputs::config_dir();
        let yaml = outputs::render_display_yaml(std::slice::from_ref(&configs));
        std::fs::write(dir.join(self.display_file), yaml)
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        if method == 2 {
            std::fs::write(
                dir.join("monitors.xml"),
                outputs::render_monitors_xml(&configs),
            )
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        tracing::info!(
            method,
            outputs = configs.len(),
            "applied monitor configuration"
        );
        if let Some(p) = configs.iter().find(|c| c.enabled && c.primary) {
            let mut set: Vec<String> = configs
                .iter()
                .filter(|c| c.enabled)
                .map(|c| c.connector.clone())
                .collect();
            set.sort_unstable();
            *CHOSEN_PRIMARY.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((set, p.connector.clone()));
            changed();
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn monitors_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property)]
    fn apply_monitors_config_allowed(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn night_light_supported(&self) -> bool {
        false // TODO(phase 4): gamma ramps through Mir
    }

    #[zbus(property)]
    fn panel_orientation_managed(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn power_save_mode(&self) -> i32 {
        0
    }
}

/// The monitor layout file umoja-mir runs with (main.rs).
static DISPLAY_FILE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// mutter's switch-monitor modes (Super+P), as gnome-shell's
/// SwitchMonitorPopup offers them.
pub const SWITCH_MIRROR: u32 = 0;
pub const SWITCH_JOIN: u32 = 1;
pub const SWITCH_EXTERNAL: u32 = 2;
pub const SWITCH_BUILTIN: u32 = 3;

/// A laptop's own panel.
fn is_builtin(connector: &str) -> bool {
    ["eDP", "LVDS", "DSI"].iter().any(|p| connector.starts_with(p))
}

/// Connectors the kernel reports as connected (on or off).
fn connected_connectors() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|e| {
            std::fs::read_to_string(e.path().join("status")).is_ok_and(|s| s.trim() == "connected")
        })
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.split_once('-').map(|(_, c)| c.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    // The built-in panel first, as mutter lays them out.
    out.sort_by_key(|c| !is_builtin(c));
    out
}

/// Configs for one of the switch-monitor modes, or None when it can't apply
/// (one monitor, no built-in panel...). `current` holds what the enabled
/// outputs show now, by connector: (width, height, rate, scale).
fn switch_configs(
    mode: u32,
    connectors: &[String],
    current: &HashMap<String, (u32, u32, f64, f64)>,
    modes: &dyn Fn(&str) -> Vec<(u32, u32)>,
) -> Option<Vec<MonitorConfig>> {
    if connectors.len() < 2 {
        return None;
    }
    let builtin: Vec<&String> = connectors.iter().filter(|c| is_builtin(c)).collect();
    let external: Vec<&String> = connectors.iter().filter(|c| !is_builtin(c)).collect();
    let on: Vec<&String> = match mode {
        SWITCH_BUILTIN if !builtin.is_empty() => builtin.clone(),
        SWITCH_EXTERNAL if !external.is_empty() => external.clone(),
        SWITCH_MIRROR | SWITCH_JOIN => connectors.iter().collect(),
        _ => return None,
    };
    // A monitor's mode: what it shows now, else the kernel's preferred one.
    let mode_of = |c: &str| -> Option<(u32, u32, f64, f64)> {
        if let Some(m) = current.get(c) {
            return Some(*m);
        }
        modes(c).first().map(|(w, h)| (*w, *h, 60.0, 1.0))
    };
    let mut out = Vec::new();
    if mode == SWITCH_MIRROR {
        // The largest size every monitor can show.
        let lists: Vec<Vec<(u32, u32)>> = on.iter().map(|c| modes(c)).collect();
        let common = lists.first()?.iter().copied().filter(|m| lists.iter().all(|l| l.contains(m))).max_by_key(|(w, h)| w * h)?;
        for (i, c) in on.iter().enumerate() {
            let rate = current.get(c.as_str()).map(|m| m.2).unwrap_or(60.0);
            out.push(MonitorConfig {
                connector: c.to_string(),
                x: 0,
                y: 0,
                scale: 1.0,
                width: common.0,
                height: common.1,
                rate,
                rotation: "normal",
                primary: i == 0,
                enabled: true,
            });
        }
    } else {
        let mut x = 0;
        for (i, c) in on.iter().enumerate() {
            let (w, h, rate, scale) = mode_of(c)?;
            out.push(MonitorConfig {
                connector: c.to_string(),
                x,
                y: 0,
                scale,
                width: w,
                height: h,
                rate,
                rotation: "normal",
                primary: i == 0,
                enabled: true,
            });
            x += (w as f64 / scale).round() as i32;
        }
    }
    for c in connectors {
        if !on.contains(&c) {
            out.push(MonitorConfig {
                connector: c.clone(),
                enabled: false,
                ..Default::default()
            });
        }
    }
    Some(out)
}

/// Super+P: apply one of the display modes and keep it (monitors.xml too,
/// as gnome-shell's switcher does). False when it doesn't apply.
pub fn switch_config(mode: u32) -> bool {
    let Some(file) = DISPLAY_FILE.get() else { return false };
    let connectors = connected_connectors();
    let current: HashMap<String, (u32, u32, f64, f64)> = OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .map(|o| {
            let (w, h) = o.pixel_size();
            (o.name.clone(), (w, h, o.refresh, o.scale))
        })
        .collect();
    let Some(configs) = switch_configs(mode, &connectors, &current, &kernel_modes) else {
        return false;
    };
    let dir = outputs::config_dir();
    let yaml = outputs::render_display_yaml(std::slice::from_ref(&configs));
    if let Err(e) = std::fs::write(dir.join(file), yaml) {
        tracing::warn!(error = %e, "switch monitors: could not write the layout");
        return false;
    }
    let _ = std::fs::write(dir.join("monitors.xml"), outputs::render_monitors_xml(&configs));
    tracing::info!(mode, "switched display mode");
    true
}

/// Serve DisplayConfig on the session bus and emit MonitorsChanged.
pub fn start(display_file: &'static str) {
    let _ = DISPLAY_FILE.set(display_file);
    crate::session::RUNTIME.spawn(async move {
        let conn = match zbus::connection::Builder::session()
            .and_then(|b| b.name(BUS_NAME))
            .and_then(|b| b.serve_at(OBJECT_PATH, DisplayConfig { display_file }))
        {
            Ok(b) => match b.build().await {
                Ok(c) => c,
                Err(e) => return tracing::warn!(error = %e, "DisplayConfig unavailable"),
            },
            Err(e) => return tracing::warn!(error = %e, "DisplayConfig unavailable"),
        };
        crate::session::keep_name(conn.clone(), BUS_NAME);
        loop {
            CHANGED.notified().await;
            // Coalesce bursts (hotplug sends several updates).
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            ensure_new_outputs_placed(display_file);
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = DisplayConfig::monitors_changed(&emitter).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeter_puts_screens_side_by_side() {
        let out = |name: &str, x: i32, w: i32, h: i32| OutputState {
            name: name.into(),
            rect: Rect::new(x, 0, w, h),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        // Mir's default: both at 0,0 (cloned).
        let mut map = BTreeMap::new();
        map.insert(1, out("DisplayPort-1-1", 0, 3440, 1440));
        map.insert(2, out("eDP-1", 0, 1920, 1200));
        let l = greeter_layout(&map).unwrap();
        assert_eq!((l[0].connector.as_str(), l[0].x), ("eDP-1", 0));
        assert_eq!((l[1].connector.as_str(), l[1].x), ("DisplayPort-1-1", 1920));
        assert_eq!((l[1].width, l[1].height), (3440, 1440));
        // Already arranged: nothing to write.
        map.insert(1, out("DisplayPort-1-1", 1920, 3440, 1440));
        assert!(greeter_layout(&map).is_none());
        // One screen: nothing to do.
        map.remove(&1);
        assert!(greeter_layout(&map).is_none());
    }

    #[test]
    fn primary_follows_choice_then_monitors_xml_then_builtin() {
        let out = |name: &str, x: i32| OutputState {
            name: name.into(),
            rect: Rect::new(x, 0, 1920, 1080),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        let mut map = BTreeMap::new();
        map.insert(1, out("HDMI-A-1", 0));
        map.insert(2, out("eDP-1", 1920));
        let none = |_: &[String]| None;
        // No config: the laptop panel, even though HDMI is at the origin.
        assert_eq!(primary_id(&map, None, none), Some(2));
        // monitors.xml says HDMI.
        assert_eq!(
            primary_id(&map, None, |_: &[String]| Some("HDMI-A-1".into())),
            Some(1)
        );
        // A Settings choice for this exact set wins over monitors.xml...
        let chosen = (vec!["HDMI-A-1".into(), "eDP-1".into()], "eDP-1".to_string());
        assert_eq!(
            primary_id(&map, Some(&chosen), |_: &[String]| Some("HDMI-A-1".into())),
            Some(2)
        );
        // ...but not once the set of monitors changed.
        let stale = (vec!["DP-1".into(), "eDP-1".into()], "DP-1".to_string());
        assert_eq!(primary_id(&map, Some(&stale), none), Some(2));
        // No built-in panel: the one at the origin.
        map.remove(&2);
        map.insert(3, out("DP-1", 1920));
        assert_eq!(primary_id(&map, None, none), Some(1));
        assert_eq!(primary_id(&BTreeMap::new(), None, none), None);
    }

    #[test]
    fn new_monitor_goes_to_the_right() {
        let yaml = outputs::render_display_yaml(&[vec![MonitorConfig {
            connector: "eDP-1".into(),
            scale: 1.0,
            width: 1920,
            height: 1200,
            rate: 60.0,
            rotation: "normal",
            enabled: true,
            ..Default::default()
        }]]);
        let listed = default_layout_outputs(&yaml).unwrap();
        assert_eq!(listed, vec![("eDP-1".to_string(), true)]);
        let out = |name: &str, w: i32, h: i32| OutputState {
            name: name.into(),
            rect: Rect::new(0, 0, w, h),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        let mut map = BTreeMap::new();
        map.insert(1, out("eDP-1", 1920, 1200));
        assert_eq!(place_new_outputs(&map, &listed), None);
        map.insert(2, out("DP-5", 2560, 1440));
        let cfg = place_new_outputs(&map, &listed).unwrap();
        let dp = cfg.iter().find(|c| c.connector == "DP-5").unwrap();
        assert_eq!((dp.x, dp.y, dp.width, dp.height), (1920, 0, 2560, 1440));
        let edp = cfg.iter().find(|c| c.connector == "eDP-1").unwrap();
        assert_eq!((edp.x, edp.y), (0, 0));
        // Written back, both are known: nothing more to do.
        let again = outputs::render_display_yaml(&[cfg]);
        let listed = default_layout_outputs(&again).unwrap();
        assert_eq!(place_new_outputs(&map, &listed), None);

        // A monitor switched off in Settings stays off and isn't "new".
        let off = outputs::render_display_yaml(&[vec![
            MonitorConfig {
                connector: "eDP-1".into(),
                scale: 1.0,
                rotation: "normal",
                enabled: true,
                ..Default::default()
            },
            MonitorConfig {
                connector: "DP-5".into(),
                enabled: false,
                ..Default::default()
            },
        ]]);
        let listed = default_layout_outputs(&off).unwrap();
        assert_eq!(
            listed,
            vec![("eDP-1".to_string(), true), ("DP-5".to_string(), false)]
        );
        map.remove(&2);
        assert_eq!(place_new_outputs(&map, &listed), None);
        map.insert(3, out("HDMI-A-1", 1920, 1080));
        let cfg = place_new_outputs(&map, &listed).unwrap();
        assert!(cfg.iter().any(|c| c.connector == "DP-5" && !c.enabled));
        let hdmi = cfg.iter().find(|c| c.connector == "HDMI-A-1").unwrap();
        assert_eq!(hdmi.x, 1920);
    }

    #[test]
    fn switch_modes() {
        let connectors = vec!["eDP-1".to_string(), "DP-1".to_string()];
        let mut current = HashMap::new();
        current.insert("eDP-1".to_string(), (2880u32, 1800u32, 60.0, 2.0));
        current.insert("DP-1".to_string(), (1920u32, 1080u32, 60.0, 1.0));
        let modes = |c: &str| -> Vec<(u32, u32)> {
            if c == "eDP-1" { vec![(2880, 1800), (1920, 1080), (1280, 720)] } else { vec![(1920, 1080), (1280, 720)] }
        };
        let join = switch_configs(SWITCH_JOIN, &connectors, &current, &modes).unwrap();
        assert_eq!(join[1].x, 1440);
        assert!(join.iter().all(|c| c.enabled));
        let mirror = switch_configs(SWITCH_MIRROR, &connectors, &current, &modes).unwrap();
        assert!(mirror.iter().all(|c| c.x == 0 && c.width == 1920));
        let ext = switch_configs(SWITCH_EXTERNAL, &connectors, &current, &modes).unwrap();
        assert!(ext.iter().any(|c| c.connector == "eDP-1" && !c.enabled));
        assert!(ext.iter().any(|c| c.connector == "DP-1" && c.enabled && c.primary));
        assert!(switch_configs(SWITCH_JOIN, &connectors[..1], &current, &modes).is_none());
    }

    #[test]
    fn kernel_connector_names() {
        assert!(same_kernel_connector("DP-1", "DisplayPort-1"));
        assert!(same_kernel_connector("eDP-1", "eDP-1"));
        assert!(same_kernel_connector("HDMI-A-2", "HDMI-A-2"));
        assert!(!same_kernel_connector("DP-2", "DisplayPort-1"));
    }

    /// Run by hand on a real machine: prints what the kernel offers.
    #[test]
    #[ignore]
    fn live_kernel_modes() {
        for e in std::fs::read_dir("/sys/class/drm").unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some((_, c)) = n.split_once('-') {
                let mir = match c.strip_prefix("DP-") {
                    Some(i) => format!("DisplayPort-{i}"),
                    None => c.to_string(),
                };
                println!("{n} ({mir}): {:?}", kernel_mode_rates(&mir));
                if let Some((card, _)) = n.split_once('-') {
                    let open = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(format!("/dev/dri/{card}"));
                    println!("  open /dev/dri/{card} rw: {:?}", open.map(|_| ()));
                    let id = std::fs::read_to_string(e.path().join("connector_id"))
                        .ok()
                        .and_then(|t| t.trim().parse::<u32>().ok());
                    println!("  connector_id {id:?}, ioctl req {:#x}", getconnector_request());
                    if let Some(id) = id {
                        println!("  drm_modes: {:?}", drm_modes(card, id));
                        println!("  last os error: {}", std::io::Error::last_os_error());
                    }
                }
            }
        }
    }

    #[test]
    fn mode_ids_round_trip() {
        assert_eq!(mode_id(2880, 1800, 120.0), "2880x1800@120.000");
        assert_eq!(
            parse_mode_id("2880x1800@120.000"),
            Some((2880, 1800, 120.0))
        );
        assert_eq!(parse_mode_id("junk"), None);
    }

    #[test]
    fn apply_request_validation() {
        // Settings sends back the 166⅔% it was offered, as a float.
        let ok = vec![(
            0,
            0,
            1.666_666_7,
            0u32,
            true,
            vec![(
                "eDP-1".to_string(),
                "2880x1800@120.000".to_string(),
                Props::new(),
            )],
        )];
        let cfg = configs_from_request(&ok).unwrap();
        assert!((cfg[0].scale - 1.666_666_7).abs() < 1e-6);
        assert_eq!(cfg[0].width, 2880);

        let bad_scale = vec![(
            0,
            0,
            3.0,
            0u32,
            true,
            vec![(
                "HDMI-1".to_string(),
                "1920x1080@60.000".to_string(),
                Props::new(),
            )],
        )];
        assert!(configs_from_request(&bad_scale).is_err());

        let rotated = vec![(
            0,
            0,
            1.0,
            1u32,
            true,
            vec![(
                "HDMI-1".to_string(),
                "1920x1080@60.000".to_string(),
                Props::new(),
            )],
        )];
        let cfg = configs_from_request(&rotated).unwrap();
        assert_eq!(cfg[0].connector, "HDMI-A-1");
        assert_eq!(cfg[0].rotation, "left");
    }

    #[test]
    fn pixel_size_accounts_for_scale_and_rotation() {
        let o = OutputState {
            name: "eDP-1".into(),
            rect: Rect::new(0, 0, 1646, 1029),
            scale: 1.75,
            refresh: 120.0,
            width_mm: 302,
            height_mm: 189,
            orientation: 0,
        };
        assert_eq!(o.pixel_size(), (2881, 1801));
        let r = OutputState {
            orientation: 90,
            rect: Rect::new(0, 0, 1080, 1920),
            scale: 1.0,
            ..o
        };
        assert_eq!(r.pixel_size(), (1920, 1080));
    }
}
