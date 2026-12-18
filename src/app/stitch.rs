//! Full-page screenshots: the page is scrolled one step at a time, a picture is
//! taken at each stop and the pictures are joined into one tall image.
//!
//! The arithmetic lives here, apart from DevTools, so it can be tested: when to
//! stop, where each picture goes, and what happens to the last one, which is
//! taken at the end of the page and overlaps the one before it.

use image::{GenericImage, RgbaImage};

/// Safety net for pages that keep growing as they are scrolled.
pub const MAX_PIECES: usize = 200;

/// Less than this many CSS pixels of movement is no movement.
const EPSILON: f64 = 0.5;

/// Whether the scroller really moved since the previous picture. When it did
/// not (the end of the page, a page that refuses to scroll, a container that
/// is not the one being scrolled) taking another picture would only repeat the
/// last one.
pub fn advanced(previous: Option<f64>, now: f64) -> bool {
    previous.is_none_or(|before| now > before + EPSILON)
}

/// Where the scroller goes after a picture taken at `at`, for a visible height
/// of `visible`. One pixel of overlap absorbs rounding, so no row is missed.
pub fn next_stop(at: f64, visible: f64) -> f64 {
    at + (visible - 1.0).max(1.0)
}

/// Whether the picture taken at `at` was the last one.
pub fn is_end(at: f64, max: f64) -> bool {
    at >= max - EPSILON
}

/// Rows of one picture that go into the result.
#[derive(Debug, PartialEq, Eq)]
pub struct Rows {
    pub piece: usize,
    /// First row taken from the picture.
    pub from: u32,
    /// Row of the result it goes to.
    pub to: u32,
    pub rows: u32,
}

/// Where the rows of each picture go. `scrolled` is where the scroller really
/// stood for each picture (CSS pixels, in the order taken), `rows` the height
/// of a picture in pixels, `scale` pixels per CSS pixel, `limit` the tallest
/// result allowed. Rows an earlier picture already supplied are not copied
/// again, so the overlap of the last picture leaves no seam and no repeat.
/// Returns the copies and the height of the result.
pub fn plan(scrolled: &[f64], rows: u32, scale: f64, limit: u32) -> (Vec<Rows>, u32) {
    let mut copies = Vec::new();
    let mut covered = 0u32;
    for (piece, &at) in scrolled.iter().enumerate() {
        let start = (at.max(0.0) * scale).round() as u32;
        let end = start.saturating_add(rows).min(limit);
        if end <= covered {
            continue;
        }
        let from = start.max(covered);
        copies.push(Rows { piece, from: from - start, to: from, rows: end - from });
        covered = end;
    }
    (copies, covered)
}

/// Join the pictures. `pieces` are what the scroller showed at each of the
/// positions in `scrolled`; `header` and `footer` are what sits above and
/// below it on the page and does not scroll with it.
pub fn stitch(pieces: &[RgbaImage], scrolled: &[f64], scale: f64, header: Option<&RgbaImage>, footer: Option<&RgbaImage>, limit: u32) -> Option<RgbaImage> {
    let first = pieces.first()?;
    let width = first.width();
    let (above, below) = (header.map_or(0, RgbaImage::height), footer.map_or(0, RgbaImage::height));
    let (copies, body) = plan(scrolled, first.height(), scale, limit.saturating_sub(above + below));
    let mut out = RgbaImage::new(width, above + body + below);
    if let Some(header) = header {
        out.copy_from(header, 0, 0).ok()?;
    }
    for copy in &copies {
        let piece = pieces.get(copy.piece)?;
        let part = image::imageops::crop_imm(piece, 0, copy.from, width, copy.rows).to_image();
        out.copy_from(&part, 0, above + copy.to).ok()?;
    }
    if let Some(footer) = footer {
        out.copy_from(footer, 0, above + body).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture `rows` high whose row `r` has the colour of `first + r`.
    fn ramp(first: u32, rows: u32) -> RgbaImage {
        RgbaImage::from_fn(4, rows, |_, y| image::Rgba([((first + y) % 256) as u8, ((first + y) / 256) as u8, 0, 255]))
    }

    fn row_id(image: &RgbaImage, y: u32) -> u32 {
        let p = image.get_pixel(0, y).0;
        u32::from(p[0]) + 256 * u32::from(p[1])
    }

    /// The page as the loop sees it: `height` tall in a window `view` tall.
    fn walk(height: f64, view: f64) -> Vec<f64> {
        let max = height - view;
        let (mut stops, mut target): (Vec<f64>, f64) = (Vec::new(), 0.0);
        loop {
            let reached = target.min(max.max(0.0));
            if !advanced(stops.last().copied(), reached) {
                break;
            }
            stops.push(reached);
            if is_end(reached, max) || stops.len() >= MAX_PIECES {
                break;
            }
            target = next_stop(reached, view);
        }
        stops
    }

    #[test]
    fn a_scroller_that_does_not_move_ends_the_loop() {
        assert!(advanced(None, 0.0));
        assert!(!advanced(Some(588.0), 588.0));
        assert!(!advanced(Some(588.0), 588.3));
        assert!(!advanced(Some(588.0), 100.0));
        assert!(advanced(Some(588.0), 1175.0));
    }

    #[test]
    fn the_loop_stops_at_the_end_of_a_page_that_never_moves() {
        // The scroller stays at 0 whatever it is asked: one picture, not eight.
        let mut stops: Vec<f64> = Vec::new();
        for _ in 0..8 {
            if !advanced(stops.last().copied(), 0.0) {
                break;
            }
            stops.push(0.0);
        }
        assert_eq!(stops, [0.0]);
    }

    #[test]
    fn the_loop_reaches_the_bottom_once() {
        let stops = walk(5600.0, 588.0);
        assert_eq!(stops.last().copied(), Some(5600.0 - 588.0));
        assert!(stops.windows(2).all(|w| w[1] > w[0]), "{stops:?}");
        assert_eq!(stops.len(), 10);
    }

    #[test]
    fn a_page_that_fits_gives_one_picture() {
        assert_eq!(walk(500.0, 588.0), [0.0]);
        assert_eq!(walk(588.0, 588.0), [0.0]);
    }

    #[test]
    fn a_runaway_page_is_cut_off() {
        let mut stops = Vec::new();
        let mut at = 0.0;
        while stops.len() < MAX_PIECES {
            stops.push(at);
            at = next_stop(at, 588.0);
        }
        assert_eq!(stops.len(), MAX_PIECES);
    }

    #[test]
    fn pictures_follow_each_other_and_the_last_is_trimmed() {
        // 5600 tall, 588 visible: stops 0, 587, …, 5012 (clamped).
        let stops = walk(5600.0, 588.0);
        let (copies, height) = plan(&stops, 588, 1.0, 16_000);
        assert_eq!(height, 5600);
        // Every row once, in order, with no gap.
        let mut next = 0;
        for copy in &copies {
            assert_eq!(copy.to, next, "{copy:?}");
            assert!(copy.rows > 0);
            next += copy.rows;
        }
        assert_eq!(next, 5600);
        // The last picture only supplies what the one before it lacked.
        let last = copies.last().unwrap();
        assert_eq!(last.from + last.rows, 588);
        assert!(last.from > 0);
    }

    #[test]
    fn the_result_is_the_page_row_for_row() {
        let (height, view) = (2000u32, 300u32);
        let stops = walk(f64::from(height), f64::from(view));
        let pieces: Vec<RgbaImage> = stops.iter().map(|&y| ramp(y as u32, view)).collect();
        let out = stitch(&pieces, &stops, 1.0, None, None, 16_000).unwrap();
        assert_eq!(out.height(), height);
        for y in 0..height {
            assert_eq!(row_id(&out, y), y, "row {y}");
        }
    }

    #[test]
    fn scaled_pages_are_stitched_in_device_pixels() {
        // Device scale 2: a picture is 600 rows for 300 CSS pixels.
        let stops = walk(1000.0, 300.0);
        let pieces: Vec<RgbaImage> = stops.iter().map(|&y| ramp((y * 2.0) as u32, 600)).collect();
        let out = stitch(&pieces, &stops, 2.0, None, None, 16_000).unwrap();
        assert_eq!(out.height(), 2000);
        for y in 0..2000 {
            assert_eq!(row_id(&out, y), y, "row {y}");
        }
    }

    #[test]
    fn a_picture_that_did_not_move_adds_nothing() {
        let (copies, height) = plan(&[0.0, 587.0, 587.0], 588, 1.0, 16_000);
        assert_eq!(height, 1175);
        assert_eq!(copies.len(), 2);
    }

    #[test]
    fn the_result_is_never_taller_than_the_limit() {
        let stops = walk(50_000.0, 588.0);
        let (copies, height) = plan(&stops, 588, 1.0, 16_000);
        assert_eq!(height, 16_000);
        assert_eq!(copies.iter().map(|c| c.rows).sum::<u32>(), 16_000);
    }

    #[test]
    fn what_does_not_scroll_stays_around_the_content() {
        // A 40-row bar above and a 20-row bar below a scroller 100 rows high.
        let (header, footer) = (RgbaImage::from_pixel(4, 40, image::Rgba([9, 0, 0, 255])), RgbaImage::from_pixel(4, 20, image::Rgba([7, 0, 0, 255])));
        let stops = walk(350.0, 100.0);
        let pieces: Vec<RgbaImage> = stops.iter().map(|&y| ramp(100 + y as u32, 100)).collect();
        let out = stitch(&pieces, &stops, 1.0, Some(&header), Some(&footer), 16_000).unwrap();
        assert_eq!(out.height(), 40 + 350 + 20);
        assert_eq!(row_id(&out, 0), 9);
        assert_eq!(row_id(&out, 40), 100);
        assert_eq!(row_id(&out, 40 + 349), 100 + 349);
        assert_eq!(row_id(&out, 40 + 350), 7);
    }

    #[test]
    fn no_pictures_no_result() {
        assert!(stitch(&[], &[], 1.0, None, None, 100).is_none());
    }
}
