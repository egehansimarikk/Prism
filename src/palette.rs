//! Accent palettes for the Material You theme.
//!
//! Material 3 derives its roles from tonal palettes in the HCT colour space.
//! This module approximates that: a role keeps the seed's hue and (HSL)
//! chroma, and its lightness is solved so the perceptual lightness (CIE L*)
//! equals the role's tone, e.g. primary = tone 40 in light mode. For the
//! stock seed `#6750A4` the result is close to the official baseline palette.

use slint::Color;

use crate::config::parse_hex_color;

/// The accent roles for one colour mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Accent {
    pub primary: Color,
    pub on_primary: Color,
    pub primary_container: Color,
    pub on_primary_container: Color,
    pub secondary_container: Color,
    pub on_secondary_container: Color,
}

/// The neutral roles for one colour mode: the surfaces and the text and
/// outlines drawn on them, tinted with the seed's hue like Material's neutral
/// and neutral-variant palettes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Surfaces {
    pub surface: Color,
    pub surface_dim: Color,
    pub surface_container_lowest: Color,
    pub surface_container_low: Color,
    pub surface_container: Color,
    pub surface_container_high: Color,
    pub surface_container_highest: Color,
    pub on_surface: Color,
    pub on_surface_variant: Color,
    pub outline: Color,
    pub outline_variant: Color,
}

impl Surfaces {
    /// `(css variable, colour)` pairs for the `prism://` pages, which name
    /// their roles `--bg`, `--card` and so on.
    pub fn page_vars(&self, light: bool) -> [(&'static str, Color); 7] {
        [
            ("bg", self.surface),
            ("card", if light { self.surface_container_low } else { self.surface_container }),
            ("card-hi", self.surface_container_high),
            ("fg", self.on_surface),
            ("muted", self.on_surface_variant),
            ("outline", self.outline),
            ("line", self.outline_variant),
        ]
    }
}

/// Light- and dark-mode neutral roles for a seed such as `#0061A4`.
///
/// Material tints its neutrals with a little of the seed's chroma (about a
/// tenth of the accent's); a grey seed therefore gives grey surfaces. The
/// tones are Material 3's: surface 98/6, containers 96..90 / 10..22, and so on.
pub fn surfaces_from_seed(hex: &str) -> (Surfaces, Surfaces) {
    let (r, g, b) = parse_hex_color(hex).unwrap_or((0x67, 0x50, 0xA4));
    let (hue, chroma) = hue_chroma(r, g, b);
    let neutral = (chroma.min(0.55) * NEUTRAL_TINT).min(MAX_NEUTRAL_CHROMA);
    let variant = neutral * 1.6;
    let n = |t: f32| tone_color(hue, neutral, t);
    let v = |t: f32| tone_color(hue, variant, t);
    let light = Surfaces {
        surface: n(98.0),
        surface_dim: n(87.0),
        surface_container_lowest: n(100.0),
        surface_container_low: n(96.0),
        surface_container: n(94.0),
        surface_container_high: n(92.0),
        surface_container_highest: n(90.0),
        on_surface: n(10.0),
        on_surface_variant: v(30.0),
        outline: v(50.0),
        outline_variant: v(80.0),
    };
    let dark = Surfaces {
        surface: n(6.0),
        surface_dim: n(6.0),
        surface_container_lowest: n(4.0),
        surface_container_low: n(10.0),
        surface_container: n(12.0),
        surface_container_high: n(17.0),
        surface_container_highest: n(22.0),
        on_surface: n(90.0),
        on_surface_variant: v(80.0),
        outline: v(60.0),
        outline_variant: v(30.0),
    };
    (light, dark)
}

/// How much of the seed's chroma the neutrals keep. The stock purple lands
/// near Material's baseline surfaces; vivid seeds stay well short of neon.
const NEUTRAL_TINT: f32 = 0.14;
/// Ceiling for the neutrals' chroma, so red and magenta seeds stay calm.
const MAX_NEUTRAL_CHROMA: f32 = 0.06;

/// Light- and dark-mode accent roles for a seed such as `#0061A4`.
/// Invalid input falls back to the stock Material seed.
pub fn from_seed(hex: &str) -> (Accent, Accent) {
    let (r, g, b) = parse_hex_color(hex).unwrap_or((0x67, 0x50, 0xA4));
    let (hue, chroma) = hue_chroma(r, g, b);
    // Very vivid seeds (pure red, …) would make neon containers.
    let chroma = chroma.clamp(0.08, 0.55);
    let secondary = chroma / 3.0;
    let tone = |c: f32, t: f32| tone_color(hue, c, t);
    let light = Accent {
        primary: tone(chroma, 40.0),
        on_primary: tone(0.0, 100.0),
        primary_container: tone(chroma, 90.0),
        on_primary_container: tone(chroma, 10.0),
        secondary_container: tone(secondary, 90.0),
        on_secondary_container: tone(secondary, 10.0),
    };
    let dark = Accent {
        primary: tone(chroma, 80.0),
        on_primary: tone(chroma, 20.0),
        primary_container: tone(chroma, 30.0),
        on_primary_container: tone(chroma, 90.0),
        secondary_container: tone(secondary, 30.0),
        on_secondary_container: tone(secondary, 90.0),
    };
    (light, dark)
}

/// HSL hue (degrees) and chroma (0..1) of an sRGB colour.
fn hue_chroma(r: u8, g: u8, b: u8) -> (f32, f32) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let c = max - min;
    if c <= f32::EPSILON {
        return (0.0, 0.0);
    }
    let h = if max == r {
        60.0 * (((g - b) / c).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / c + 2.0)
    } else {
        60.0 * ((r - g) / c + 4.0)
    };
    (h, c)
}

/// The colour with `hue` and HSL chroma `chroma` (clamped to what the
/// lightness allows) whose perceptual lightness (CIE L*) equals `tone`, like
/// a Material tonal-palette entry. L* grows monotonically with HSL lightness
/// at fixed hue and chroma, so a bisection finds it.
fn tone_color(hue: f32, chroma: f32, tone: f32) -> Color {
    let target = tone.clamp(0.0, 100.0);
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if lstar(hsl(hue, chroma, mid)) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let (r, g, b) = hsl(hue, chroma, (lo + hi) / 2.0);
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color::from_rgb_u8(to_u8(r), to_u8(g), to_u8(b))
}

/// sRGB (0..1) from hue, chroma and HSL lightness.
fn hsl(hue: f32, chroma: f32, l: f32) -> (f32, f32, f32) {
    let c = chroma.min(1.0 - (2.0 * l - 1.0).abs());
    let hp = hue / 60.0;
    let x = c * (1.0 - (hp.rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    (r + m, g + m, b + m)
}

/// CIE L* (0..100) of an sRGB colour.
fn lstar((r, g, b): (f32, f32, f32)) -> f32 {
    let linear = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let y = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
    let f = if y > 216.0 / 24389.0 { y.cbrt() } else { (24389.0 / 27.0 * y + 16.0) / 116.0 };
    116.0 * f - 16.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(c: Color) -> (u8, u8, u8) {
        (c.red(), c.green(), c.blue())
    }

    fn close(a: (u8, u8, u8), b: (u8, u8, u8), tolerance: i32) -> bool {
        (a.0 as i32 - b.0 as i32).abs() <= tolerance
            && (a.1 as i32 - b.1 as i32).abs() <= tolerance
            && (a.2 as i32 - b.2 as i32).abs() <= tolerance
    }

    #[test]
    fn stock_seed_is_close_to_the_material_baseline() {
        let (light, dark) = from_seed("#6750A4");
        assert!(close(rgb(light.primary), (0x67, 0x50, 0xa4), 16), "{:?}", rgb(light.primary));
        assert!(close(rgb(light.primary_container), (0xea, 0xdd, 0xff), 16));
        assert!(close(rgb(dark.primary), (0xd0, 0xbc, 0xff), 24), "{:?}", rgb(dark.primary));
        assert_eq!(rgb(light.on_primary), (255, 255, 255));
    }

    fn luma(c: Color) -> u32 {
        c.red() as u32 + c.green() as u32 + c.blue() as u32
    }

    fn spread(c: Color) -> i32 {
        let ch = [c.red() as i32, c.green() as i32, c.blue() as i32];
        ch.iter().max().unwrap() - ch.iter().min().unwrap()
    }

    #[test]
    fn stock_seed_surfaces_are_close_to_the_material_baseline() {
        let (light, dark) = surfaces_from_seed("#6750A4");
        assert!(close(rgb(light.surface), (0xfe, 0xf7, 0xff), 8), "{:?}", rgb(light.surface));
        assert!(close(rgb(light.surface_container_high), (0xec, 0xe6, 0xf0), 10), "{:?}", rgb(light.surface_container_high));
        assert!(close(rgb(dark.surface), (0x14, 0x12, 0x18), 8), "{:?}", rgb(dark.surface));
        assert!(close(rgb(dark.surface_container_high), (0x2b, 0x29, 0x30), 10), "{:?}", rgb(dark.surface_container_high));
        assert!(close(rgb(dark.on_surface), (0xe6, 0xe0, 0xe9), 12), "{:?}", rgb(dark.on_surface));
    }

    #[test]
    fn surfaces_follow_the_seed_hue() {
        // Blue seed: blue is the strongest channel in every dark surface.
        let (_, dark) = surfaces_from_seed("#0061A4");
        for c in [dark.surface, dark.surface_container, dark.surface_container_highest, dark.outline_variant] {
            assert!(c.blue() > c.red() && c.blue() >= c.green(), "{:?}", rgb(c));
        }
        // Green seed: green leads in light surfaces.
        let (light, _) = surfaces_from_seed("#006E1C");
        for c in [light.surface_container, light.surface_container_highest, light.outline_variant] {
            assert!(c.green() > c.red() && c.green() > c.blue(), "{:?}", rgb(c));
        }
        // Different seeds give visibly different chrome, not the same grey.
        let (_, red) = surfaces_from_seed("#BA1A1A");
        assert!(rgb(red.surface_container_high) != rgb(dark.surface_container_high));
        assert!(red.surface_container_high.red() > red.surface_container_high.blue());
    }

    #[test]
    fn tint_is_visible_but_never_garish() {
        for seed in crate::config::ACCENT_SWATCHES {
            let (light, dark) = surfaces_from_seed(seed);
            for (mode, s) in [("light", light), ("dark", dark)] {
                for c in [s.surface_container_low, s.surface_container, s.surface_container_high, s.surface_container_highest] {
                    assert!(spread(c) >= 4, "{seed} {mode} too grey: {:?}", rgb(c));
                    assert!(spread(c) <= 30, "{seed} {mode} too vivid: {:?}", rgb(c));
                }
            }
        }
    }

    #[test]
    fn surfaces_step_in_tone_and_text_stays_readable() {
        for seed in crate::config::ACCENT_SWATCHES {
            let (light, dark) = surfaces_from_seed(seed);
            assert!(luma(light.surface_container_lowest) >= luma(light.surface));
            assert!(luma(light.surface) > luma(light.surface_container));
            assert!(luma(light.surface_container) > luma(light.surface_container_high));
            assert!(luma(light.surface_container_high) > luma(light.surface_container_highest));
            assert!(luma(dark.surface_container_lowest) < luma(dark.surface));
            assert!(luma(dark.surface) < luma(dark.surface_container));
            assert!(luma(dark.surface_container) < luma(dark.surface_container_high));
            assert!(luma(dark.surface_container_high) < luma(dark.surface_container_highest));
            // Tone gaps (L*) that keep body text and secondary text readable.
            for s in [light, dark] {
                let gap = |a: Color, b: Color| (lstar_of(a) - lstar_of(b)).abs();
                assert!(gap(s.on_surface, s.surface_container_highest) >= 60.0, "{seed}");
                assert!(gap(s.on_surface_variant, s.surface_container_highest) >= 45.0, "{seed}");
            }
        }
    }

    #[test]
    fn page_vars_pick_the_card_tone_per_mode() {
        let (light, dark) = surfaces_from_seed("#006A6A");
        let get = |s: &Surfaces, is_light, name| s.page_vars(is_light).into_iter().find(|(n, _)| *n == name).unwrap().1;
        assert_eq!(get(&light, true, "card"), light.surface_container_low);
        assert_eq!(get(&dark, false, "card"), dark.surface_container);
        assert_eq!(get(&dark, false, "bg"), dark.surface);
        assert_eq!(get(&dark, false, "line"), dark.outline_variant);
    }

    #[test]
    fn grey_and_invalid_seeds_give_neutral_or_stock_surfaces() {
        let (light, dark) = surfaces_from_seed("#808080");
        for c in [light.surface_container, dark.surface_container, dark.on_surface] {
            assert!(spread(c) <= 1, "{:?}", rgb(c));
        }
        assert_eq!(surfaces_from_seed("nonsense"), surfaces_from_seed("#6750A4"));
    }

    fn lstar_of(c: Color) -> f32 {
        lstar((c.red() as f32 / 255.0, c.green() as f32 / 255.0, c.blue() as f32 / 255.0))
    }

    #[test]
    fn tones_order_by_lightness_and_bad_input_falls_back() {
        let (light, dark) = from_seed("#0061A4");
        let luma = |c: Color| c.red() as u32 + c.green() as u32 + c.blue() as u32;
        assert!(luma(light.primary_container) > luma(light.primary));
        assert!(luma(dark.primary) > luma(dark.primary_container));
        assert_eq!(from_seed("nonsense"), from_seed("#6750A4"));
        // Greys have no hue but still produce a usable palette.
        let (grey, _) = from_seed("#808080");
        assert!(luma(grey.primary_container) > luma(grey.primary));
    }
}
