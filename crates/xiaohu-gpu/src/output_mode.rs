//! The output mode and the sizes of the display planes composited into it
//! are independent. In particular a 1080p scene can carry a 4K UI plane.
use std::sync::OnceLock;

type Size = (u32, u32);
static SELECTED: OnceLock<Size> = OnceLock::new();
static MAX_IMPLICIT: OnceLock<Size> = OnceLock::new();

/// Set at launch only; the title's resolution setting requires a restart.
pub fn set_present_size(width: u32, height: u32) {
    if width != 0 && height != 0 {
        let _ = SELECTED.set((width, height));
    }
}

/// Caps implicit swapchain sizing (used when no explicit resolution was requested)
/// so a high-res UI overlay plane does not inflate a default Series S swapchain to 4K.
pub fn set_default_present_cap(width: u32, height: u32) {
    if width != 0 && height != 0 {
        let _ = MAX_IMPLICIT.set((width, height));
    }
}

/// Whether the display is exactly the selected size even where a plane of
/// the title's is larger: with a native ultrawide mode (the title presents
/// that size itself), or on request (`XIAOHU_EXACT_OUTPUT=1` /
/// `VICTORY_EXACT_OUTPUT=1`). Otherwise a selected size smaller than the
/// title's largest plane leaves the display at that plane's size, as it was
/// before the size could be selected: the interface plane (4K) is then shown
/// with all its pixels instead of scaled down into a 1080p display.
fn exact() -> bool {
    static EXACT: OnceLock<bool> = OnceLock::new();
    *EXACT.get_or_init(|| {
        let asked = ["XIAOHU_EXACT_OUTPUT", "VICTORY_EXACT_OUTPUT"]
            .into_iter()
            .any(|k| std::env::var(k).is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true")));
        let native = xiaohu_core::NATIVE_OUTPUT.get().is_some();
        tracing::info!(
            asked,
            native,
            "display: a selected size smaller than the title's largest plane is kept exactly only on request \
             (XIAOHU_EXACT_OUTPUT=1) or in a native ultrawide mode"
        );
        asked || native
    })
}

pub(crate) fn for_planes(scene: Size, overlays: impl Iterator<Item = Size>) -> Size {
    let selected = SELECTED.get().copied();
    resolve(selected, MAX_IMPLICIT.get().copied(), scene, overlays, selected.is_some() && exact())
}

fn resolve(selected: Option<Size>, cap: Option<Size>, scene: Size, overlays: impl Iterator<Item = Size>, exact: bool) -> Size {
    let (w, h) = overlays.fold(scene, |(w, h), (x, y)| (w.max(x), h.max(y)));
    match selected {
        // The selected size, where it is asked for exactly or holds every plane.
        Some(s) if exact || (s.0 >= w && s.1 >= h) => s,
        // A selected size smaller than a plane: the planes' size, as before.
        Some(_) => (w, h),
        None => match cap {
            Some((cw, ch)) => (w.min(cw), h.min(ch)),
            None => (w, h),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_gameplay_and_hud_toggles_do_not_resize_an_exact_output() {
        let hd = (1920, 1080);
        let uhd = (3840, 2160);
        for output in [hd, (2560, 1440), uhd] {
            for (scene, planes) in [(uhd, &[][..]), (hd, &[uhd][..]), (hd, &[][..])] {
                assert_eq!(resolve(Some(output), None, scene, planes.iter().copied(), true), output);
            }
        }
    }

    #[test]
    fn a_selected_size_smaller_than_a_plane_leaves_the_display_at_the_planes_size_unless_exact() {
        let hd = (1920, 1080);
        let uhd = (3840, 2160);
        // The small-console default of the launcher: a 1080p scene under the 4K interface.
        assert_eq!(resolve(Some(hd), None, hd, [uhd].into_iter(), false), uhd);
        assert_eq!(resolve(Some(hd), None, hd, [uhd].into_iter(), true), hd);
        // A selected size that holds every plane is kept either way.
        assert_eq!(resolve(Some(uhd), None, hd, [uhd].into_iter(), false), uhd);
        assert_eq!(resolve(Some((2560, 1440)), None, hd, [].into_iter(), false), (2560, 1440));
    }

    #[test]
    fn without_a_mode_the_title_still_sizes_the_display_with_all_its_planes() {
        assert_eq!(resolve(None, None, (1280, 720), [].into_iter(), false), (1280, 720));
        assert_eq!(resolve(None, None, (1920, 1080), [(3840, 2160)].into_iter(), false), (3840, 2160));
        assert_eq!(resolve(None, None, (1920, 1200), [(2560, 1080)].into_iter(), false), (2560, 1200));
    }

    #[test]
    fn series_s_default_cap_prevents_4k_ui_overlay_from_inflating_swapchain_but_preserves_explicit_mode() {
        let cap = Some((1920, 1080));
        assert_eq!(resolve(None, cap, (1920, 1080), [(3840, 2160)].into_iter(), false), (1920, 1080));
        assert_eq!(resolve(None, cap, (1280, 720), [].into_iter(), false), (1280, 720));
        assert_eq!(resolve(Some((2560, 1440)), cap, (2560, 1440), [(3840, 2160)].into_iter(), true), (2560, 1440));
    }
}
