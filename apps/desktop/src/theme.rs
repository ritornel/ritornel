//! Desktop artwork, its cache and the native-style Settings accent.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use gpui::{Rgba, rgba};
pub(crate) use ritornel_ui::theme::*;

use crate::accent;

/// The system's accent as its own controls wear it, for the controls drawn
/// to look like them (`settings/controls.rs`), darkened where their white
/// knob would not show on it (`accent::control`): the system's default
/// where it names none (`platform::CONTROL_ACCENT`).
pub(crate) fn system_accent() -> Rgba {
    rgba(SYSTEM_ACCENT.load(Ordering::Relaxed))
}

/// `system_accent`, worked out as the accent changes.
static SYSTEM_ACCENT: AtomicU32 = AtomicU32::new(crate::platform::CONTROL_ACCENT);

/// The system's accent as its own controls wear it: `system`'s, or the
/// system's default where it names none.
fn control_accent(system: Option<Rgba>) -> u32 {
    system.map_or(crate::platform::CONTROL_ACCENT, |system| {
        accent::hex(accent::control(system))
    })
}

/// Follows the system's accent, `None` where it leaves the app its own;
/// whether that changed the palette. `RITORNEL_GPUI_ACCENT=#rrggbb` or
/// `none` holds one, for a developer's pictures, without changing the
/// system's.
pub(crate) fn follow_accent(system: Option<Rgba>) -> bool {
    static HELD: OnceLock<Option<Option<Rgba>>> = OnceLock::new();
    let held = HELD.get_or_init(|| {
        std::env::var("RITORNEL_GPUI_ACCENT")
            .ok()
            .and_then(|value| accent::parse(&value))
    });
    let system = (*held).unwrap_or(system);

    let control = control_accent(system);
    let changed = SYSTEM_ACCENT.swap(control, Ordering::Relaxed) != control;
    set_accent(system) || changed
}

/// Most soft-colour pictures kept while scrolling (never evicting entries
/// drawn in the current or previous frame).
const SOFT_CAPACITY: usize = 64;
/// Byte budget for soft-colour pictures kept while scrolling.
const SOFT_BUDGET: usize = 16 * 1024 * 1024;
/// Soft-colour pictures kept at rest beyond what is still on screen.
const SOFT_REST_KEEP: usize = 16;
/// Byte budget for soft-colour pictures kept at rest.
const SOFT_REST_BUDGET: usize = 4 * 1024 * 1024;
/// Number of frame ticks an entry is protected after its last use, so calling
/// `flush_soft` from both the wall and the player bar in the same frame still
/// shields every visible tile across repaints.
const SOFT_FRAME_GUARD: u64 = 3;

/// Painted soft colours, by name and side, least recently used first out, and
/// evicted pictures waiting to be dropped from the sprite atlas.
#[derive(Default)]
struct SoftCache {
    entries:
        std::collections::HashMap<(String, u32), (std::sync::Arc<gpui::RenderImage>, usize, u64)>,
    bytes: usize,
    frame: u64,
    evicted: Vec<std::sync::Arc<gpui::RenderImage>>,
}

impl SoftCache {
    fn advance_frame(&mut self) {
        self.frame += 1;
    }

    fn get_or_insert(&mut self, name: &str, side: u32) -> std::sync::Arc<gpui::RenderImage> {
        let key = (name.to_owned(), side);
        if let Some((image, _, used)) = self.entries.get_mut(&key) {
            *used = self.frame;
            return std::sync::Arc::clone(image);
        }
        let image = std::sync::Arc::new(soft_image(name, side));
        let bytes = (side as usize)
            .saturating_mul(side as usize)
            .saturating_mul(4);
        self.bytes += bytes;
        self.entries
            .insert(key, (std::sync::Arc::clone(&image), bytes, self.frame));
        self.shrink(SOFT_CAPACITY, SOFT_BUDGET);
        image
    }

    /// Evicts the oldest entries that have not been drawn in recent frames
    /// until at most `keep` entries and `keep_bytes` remain (or only recently
    /// drawn entries are left).
    fn shrink(&mut self, keep: usize, keep_bytes: usize) -> usize {
        if self.entries.len() <= keep && self.bytes <= keep_bytes {
            return 0;
        }
        let mut order: Vec<(u64, (String, u32))> = self
            .entries
            .iter()
            .filter(|(_, (_, _, used))| used.saturating_add(SOFT_FRAME_GUARD) < self.frame)
            .map(|(key, (_, _, used))| (*used, key.clone()))
            .collect();
        order.sort_unstable_by_key(|(used, _)| *used);
        let mut removed = 0;
        for (_, key) in order {
            if self.entries.len() <= keep && self.bytes <= keep_bytes {
                break;
            }
            if let Some((image, bytes, _)) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(bytes);
                self.evicted.push(image);
                removed += 1;
            }
        }
        removed
    }

    /// Takes evicted pictures that nothing else still holds, so they can be
    /// removed from the sprite atlas without disturbing a copy still in flight.
    fn take_unshared_evicted(&mut self) -> Vec<std::sync::Arc<gpui::RenderImage>> {
        crate::covers::take_unshared(&mut self.evicted)
    }
}

thread_local! {
    static SOFT: std::cell::RefCell<SoftCache> = Default::default();
}

/// `soft_image`, kept for the most recently used tiles and dropped from the
/// sprite atlas when evicted (`flush_soft`).
pub(crate) fn soft_cached(name: &str, side: u32) -> std::sync::Arc<gpui::RenderImage> {
    SOFT.with(|soft| soft.borrow_mut().get_or_insert(name, side))
}

/// Whether `image` is one of the soft-colour cache's, kept or evicted: the
/// cache drops it from the sprite atlas itself.
pub(crate) fn soft_holds(image: &std::sync::Arc<gpui::RenderImage>) -> bool {
    SOFT.with(|soft| {
        let cache = soft.borrow();
        cache
            .entries
            .values()
            .any(|(held, _, _)| std::sync::Arc::ptr_eq(held, image))
            || cache
                .evicted
                .iter()
                .any(|held| std::sync::Arc::ptr_eq(held, image))
    })
}

/// Advances the soft-cache frame clock and drops any evicted soft-colour
/// pictures from every window's sprite atlas once no view or flight holds them.
pub(crate) fn flush_soft(window: &mut gpui::Window, cx: &mut gpui::App) {
    let gone = SOFT.with(|soft| {
        let mut cache = soft.borrow_mut();
        cache.advance_frame();
        if cache.evicted.is_empty() {
            return Vec::new();
        }
        cache.take_unshared_evicted()
    });
    for image in gone {
        cx.drop_image(image, Some(window));
    }
}

/// At rest, trims cached soft-colour pictures not drawn in recent frames down
/// to `SOFT_REST_KEEP` and drops evicted ones from every window's sprite atlas.
pub(crate) fn trim_soft(window: &mut gpui::Window, cx: &mut gpui::App) {
    let (removed, gone) = SOFT.with(|soft| {
        let mut cache = soft.borrow_mut();
        let removed = cache.shrink(SOFT_REST_KEEP, SOFT_REST_BUDGET);
        let gone = cache.take_unshared_evicted();
        (removed, gone)
    });
    let dropped = !gone.is_empty();
    for image in gone {
        cx.drop_image(image, Some(window));
    }
    if removed > 0 || dropped {
        crate::platform::give_back();
    }
}

/// Soft placeholder artwork for a record with no cover: two glows of
/// related hues over a dark ground, approximating two radial gradient
/// layers. GPUI has only linear gradients, so it is painted here, `side`
/// pixels square—the exact pixels it is drawn at, since GPUI's atlas has no
/// padding and an image drawn larger than its pixels bleeds its neighbours.
pub(crate) fn soft_image(name: &str, side: u32) -> gpui::RenderImage {
    let mut pixels = soft_pixels(name, side);
    // BGRA for GPUI.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    gpui::RenderImage::new(vec![image::Frame::new(pixels)])
}

/// The same soft colour, as RGBA pixels, for blurring as a picture is.
pub(crate) fn soft_pixels(name: &str, side: u32) -> image::RgbaImage {
    let h = hash(name);
    // Shifted and divided as signed 32-bit values, so these can be negative;
    // changing that would change every placeholder colour.
    let signed = h as i32;
    let h1 = (h % 360) as f32;
    let h2 = (h1 as i32 + 40 + (signed >> 9) % 80).rem_euclid(360) as f32;
    let x = (25 + (signed >> 3) % 40) as f32 / 100.;
    let y = (25 + (signed >> 6) % 40) as f32 / 100.;
    let ground = hsl(h1, 0.12, 0.19);
    // Each glow: its centre, its colour, and its radius (`far * stop`),
    // computed once before the pixel loop.
    let radius = |(cx, cy): (f32, f32), stop: f32| {
        let far = [(0f32, 0f32), (1., 0.), (0., 1.), (1., 1.)]
            .iter()
            .map(|(fx, fy)| ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt())
            .fold(0f32, f32::max);
        far * stop
    };
    let glows = [
        (
            (1. - x, 1. - y),
            hsl(h2, 0.30, 0.40),
            radius((1. - x, 1. - y), 0.62),
        ),
        ((x, y), hsl(h1, 0.34, 0.52), radius((x, y), 0.58)),
    ];
    let inv_side = 1. / side.max(1) as f32;
    let mut pixels = image::RgbaImage::new(side, side);
    for (px, py, out) in pixels.enumerate_pixels_mut() {
        let (u, v) = ((px as f32 + 0.5) * inv_side, (py as f32 + 0.5) * inv_side);
        let mut color = ground;
        // The second layer is painted first: CSS's first layer is on top.
        for ((cx, cy), glow, reach) in glows {
            let t = (((u - cx).powi(2) + (v - cy).powi(2)).sqrt() / reach).min(1.);
            let alpha = 0.9 * (1. - t);
            for (channel, glowing) in color.iter_mut().zip(glow) {
                *channel = *channel * (1. - alpha) + glowing * alpha;
            }
        }
        let byte = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
        *out = image::Rgba([byte(color[0]), byte(color[1]), byte(color[2]), 255]);
    }
    pixels
}

/// A hue as the deep colour used to paint a banner while its picture loads,
/// independent of palette.
pub(crate) fn deep(color: Option<ritornel_contract::DominantColor>) -> Option<Rgba> {
    let color = color?;
    let saturation = f32::from(color.saturation.clamp(18, 58)) / 100.;
    let [r, g, b] = hsl(f32::from(color.hue), saturation, 0.22);
    Some(Rgba { r, g, b, a: 1. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_controls_wear_the_system_s_accent_or_its_default() {
        assert_eq!(control_accent(None), crate::platform::CONTROL_ACCENT);
        // The default keeps a white knob at 3:1 on it, as a named accent is
        // darkened to.
        let knob = rgba(0xffffffff);
        let ratio = accent::contrast(rgba(crate::platform::CONTROL_ACCENT), knob);
        assert!(ratio >= accent::CONTROL_CONTRAST, "{ratio:.2}");
        for system in [0xffc600ff, 0x8c8c8cff, 0x007affff] {
            let control = control_accent(Some(rgba(system)));
            assert_eq!(control, accent::hex(accent::control(rgba(system))));
            let ratio = accent::contrast(rgba(control), knob);
            assert!(
                ratio >= accent::CONTROL_CONTRAST,
                "{system:08x}: {ratio:.2}"
            );
        }
    }

    #[test]
    fn soft_cache_queues_evicted_images_until_unshared() {
        let mut cache = SoftCache::default();
        let held = cache.get_or_insert("held", 8);
        // Move past the frame guard so `held` becomes eligible for eviction.
        for _ in 0..=SOFT_FRAME_GUARD {
            cache.advance_frame();
        }
        for i in 0..SOFT_CAPACITY {
            let _ = cache.get_or_insert(&format!("item-{i}"), 8);
        }
        assert_eq!(cache.entries.len(), SOFT_CAPACITY);
        assert_eq!(cache.evicted.len(), 1);
        // Still held outside the cache, so not ready to drop from the atlas yet.
        assert!(cache.take_unshared_evicted().is_empty());
        drop(held);
        assert_eq!(cache.take_unshared_evicted().len(), 1);
        assert!(cache.evicted.is_empty());
    }

    #[test]
    fn a_soft_picture_is_known_as_the_caches_kept_or_evicted() {
        let kept = soft_cached("known-kept", 8);
        assert!(soft_holds(&kept));
        let own = std::sync::Arc::new(soft_image("known-kept", 8));
        assert!(!soft_holds(&own));
        // Evicted, it is still the cache's to let go.
        SOFT.with(|soft| {
            let mut cache = soft.borrow_mut();
            let key = ("known-kept".to_owned(), 8);
            if let Some((image, bytes, _)) = cache.entries.remove(&key) {
                cache.bytes = cache.bytes.saturating_sub(bytes);
                cache.evicted.push(image);
            }
        });
        assert!(soft_holds(&kept));
    }

    #[test]
    fn soft_cache_evicts_by_byte_budget() {
        let mut cache = SoftCache::default();
        // 512x512 RGBA = 1 MiB each; inserting 20 across aged frames must trim
        // down to SOFT_BUDGET (16 MiB) even though count < SOFT_CAPACITY (64).
        for i in 0..20 {
            let _ = cache.get_or_insert(&format!("big-{i}"), 512);
            for _ in 0..=SOFT_FRAME_GUARD {
                cache.advance_frame();
            }
        }
        assert!(cache.bytes <= SOFT_BUDGET);
        assert!(cache.entries.len() <= 16);
        assert!(!cache.evicted.is_empty());
    }

    #[test]
    fn soft_cache_protects_visible_tiles_across_rest_trim_and_wide_frames() {
        let mut cache = SoftCache::default();
        // Even more than SOFT_CAPACITY tiles drawn in one frame stay cached
        // without thrashing within the frame.
        let wide_count = SOFT_CAPACITY + 10;
        let ids: Vec<_> = (0..wide_count)
            .map(|i| cache.get_or_insert(&format!("visible-{i}"), 8).id)
            .collect();
        assert_eq!(cache.entries.len(), wide_count);
        assert!(cache.evicted.is_empty());

        // Simulate stationary repaints (wall + player bar flushing each frame)
        // with 30 visible soft tiles (> SOFT_REST_KEEP). Trimming before the
        // wall looks up its tiles must not evict or regenerate any of them.
        for _ in 0..3 {
            cache.advance_frame(); // wall flush
            let _ = cache.shrink(SOFT_REST_KEEP, SOFT_REST_BUDGET);
            for (i, expected_id) in ids.iter().enumerate().take(30) {
                let got = cache.get_or_insert(&format!("visible-{i}"), 8);
                assert_eq!(got.id, *expected_id);
            }
            cache.advance_frame(); // player bar flush
        }

        // Once off-screen tiles age past the frame guard, trimming evicts them
        // while keeping the 30 visible tiles intact.
        for _ in 0..=SOFT_FRAME_GUARD {
            cache.advance_frame();
        }
        // Touch the 30 visible tiles on the current frame, then trim.
        for (i, expected_id) in ids.iter().enumerate().take(30) {
            let got = cache.get_or_insert(&format!("visible-{i}"), 8);
            assert_eq!(got.id, *expected_id);
        }
        cache.advance_frame();
        let _ = cache.shrink(SOFT_REST_KEEP, SOFT_REST_BUDGET);
        assert_eq!(cache.entries.len(), 30);
        assert_eq!(cache.take_unshared_evicted().len(), wide_count - 30);
    }

    #[test]
    fn soft_cache_keeps_recently_used_entries_when_trimmed() {
        let mut cache = SoftCache::default();
        for i in 0..32 {
            let _ = cache.get_or_insert(&format!("item-{i}"), 8);
        }
        cache.advance_frame();
        // Touch item-0 on a later frame so it is newer than item-1..31.
        let kept = cache.get_or_insert("item-0", 8);
        for _ in 0..=SOFT_FRAME_GUARD {
            cache.advance_frame();
        }
        let removed = cache.shrink(SOFT_REST_KEEP, SOFT_REST_BUDGET);
        assert_eq!(removed, 32 - SOFT_REST_KEEP);
        assert_eq!(cache.entries.len(), SOFT_REST_KEEP);
        assert!(cache.entries.contains_key(&("item-0".to_owned(), 8)));
        drop(kept);
        assert_eq!(cache.take_unshared_evicted().len(), removed);
    }
}
