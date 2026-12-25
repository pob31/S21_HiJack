//! Physical display metrics (real PPI) for DPI-aware UI scaling.
//!
//! egui only knows the OS scale factor (`native_pixels_per_point`), which is
//! correct on a properly-configured display but *lies* when a high-PPI panel
//! is run at 100%. To scale the UI to a consistent physical size we need each
//! monitor's true pixel density, which means querying physical dimensions
//! per-platform:
//!
//! - **macOS** — Core Graphics (`CGDisplayScreenSize` + the active display
//!   mode's backing pixels).
//! - **Windows** — the raw-DPI monitor API (`GetDpiForMonitor`/`MDT_RAW_DPI`),
//!   which returns the physical DPI Windows derives from the monitor's EDID,
//!   independent of the user's scaling setting.
//! - **Linux** — DRM sysfs EDID (`/sys/class/drm/*/edid`), no extra dependency
//!   (covers Raspberry Pi and Wayland without X11 deps).
//!
//! Every backend is best-effort: on any failure it omits that monitor (or
//! returns an empty list), and the caller falls back to respecting the OS
//! scale factor. Nothing here can break the UI.

#[cfg(any(target_os = "linux", test))]
mod edid;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

/// Physical metrics for one monitor. `px_*` is the current framebuffer
/// resolution (used to match the monitor egui reports), `mm_*` its physical
/// size, and `ppi` the derived horizontal pixel density.
#[derive(Clone, Copy, Debug)]
pub struct MonitorMetrics {
    pub px_w: u32,
    pub px_h: u32,
    pub mm_w: f32,
    pub mm_h: f32,
    pub ppi: f32,
}

/// Enumerate all monitors with their physical metrics. Best-effort: returns an
/// empty list on an unsupported platform or total failure, and silently skips
/// any individual monitor whose physical size can't be determined. A monitor
/// whose reported size can't be real is listed with `ppi` 0 (unknown).
pub fn enumerate() -> Vec<MonitorMetrics> {
    let mut monitors = enumerate_raw();
    for m in &mut monitors {
        if !plausible_size(m) {
            m.ppi = 0.0;
        }
    }
    monitors
}

/// False for the sizes some EDIDs carry instead of the real one: the aspect
/// ratio (16:9 or 16:10, as mm or cm), or anything giving an absurd density.
/// 40–600 PPI spans a wall-mounted TV to a phone-class panel.
fn plausible_size(m: &MonitorMetrics) -> bool {
    const ASPECT_ONLY: [(f32, f32); 4] = [(160.0, 90.0), (160.0, 100.0), (16.0, 9.0), (16.0, 10.0)];
    (40.0..=600.0).contains(&m.ppi) && !ASPECT_ONLY.contains(&(m.mm_w, m.mm_h))
}

fn enumerate_raw() -> Vec<MonitorMetrics> {
    #[cfg(target_os = "windows")]
    {
        windows::enumerate()
    }
    #[cfg(target_os = "macos")]
    {
        macos::enumerate()
    }
    #[cfg(target_os = "linux")]
    {
        linux::enumerate()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Horizontal pixel density from a pixel width and physical width in mm.
/// Returns 0.0 if the physical size is unusable (caller treats 0 as unknown).
#[allow(dead_code)] // unused on Windows, whose backend reports ppi directly
pub(crate) fn ppi_from(px_w: u32, mm_w: f32) -> f32 {
    if mm_w <= 0.0 {
        0.0
    } else {
        px_w as f32 / (mm_w / 25.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit model-persistence-6: an EDID giving 160×90 mm at 1080p blew the
    /// UI up about 3.5 times.
    #[test]
    fn made_up_sizes_are_not_taken_for_real() {
        let plausible = |px_w, px_h, mm_w, mm_h| {
            plausible_size(&MonitorMetrics {
                px_w,
                px_h,
                mm_w,
                mm_h,
                ppi: ppi_from(px_w, mm_w),
            })
        };
        assert!(!plausible(1920, 1080, 160.0, 90.0));
        assert!(!plausible(1920, 1200, 160.0, 100.0));
        assert!(!plausible(1920, 1080, 16.0, 9.0));
        assert!(!plausible(1920, 1080, 50.0, 30.0));
        assert!(plausible(1920, 1080, 531.0, 299.0), "24 inch");
        assert!(plausible(800, 480, 154.0, 86.0), "Pi touchscreen");
        assert!(plausible(3840, 2400, 288.0, 180.0), "13 inch 4K laptop");
    }
}
