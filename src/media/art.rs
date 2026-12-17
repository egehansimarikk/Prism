//! Artwork for the media popover and MPRIS: one download per picture, decoded once into a
//! crisp thumbnail and a blurred backdrop.

use std::io::Cursor;
use std::sync::Arc;

use image::imageops::FilterType;
use image::{ImageReader, Limits, RgbaImage};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Twice the size it is drawn at, so that it stays sharp on scaled screens.
const THUMB_SIDE: u32 = 144;
/// The backdrop is this small and stretched by the renderer, which widens the blur for free.
const BACKDROP_SIDE: u32 = 96;
const BACKDROP_SIGMA: f32 = 7.0;
const MAX_DIMENSION: u32 = 8192;
/// Pictures kept although no player shows them any more.
const SPARE: usize = 2;

/// Both buffers are reference-counted and `Send`; Slint images are made from them on the UI thread.
#[derive(Debug)]
pub struct Pictures {
    pub thumb: SharedPixelBuffer<Rgba8Pixel>,
    pub backdrop: SharedPixelBuffer<Rgba8Pixel>,
}

fn buffer(pixels: &RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height())
}

/// The video a `*.ytimg.com` thumbnail belongs to.
fn thumbnail_video(url: &url::Url) -> Option<&str> {
    let mut path = url.path_segments()?;
    let ytimg = url.host_str()?.ends_with(".ytimg.com");
    (ytimg && matches!(path.next()?, "vi" | "vi_webp")).then(|| path.next()).flatten()
}

/// The video of a `youtube.com/watch?v=` or `youtu.be/` page. YouTube Music is left alone: its
/// artwork is the album cover, which a video thumbnail would replace.
fn watched_video(page: &url::Url) -> Option<String> {
    match page.host_str()? {
        "youtube.com" | "www.youtube.com" | "m.youtube.com" if page.path() == "/watch" => page.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned()),
        "youtu.be" => page.path_segments()?.next().map(String::from),
        _ => None,
    }
}

/// Where to look for a track's picture, best first: what the player names, then YouTube's JPEG
/// thumbnail of the video. The thumbnails YouTube names in `mediaSession` are served as AVIF
/// (which is not decoded here) under a `.jpg` name.
pub fn candidates(art: &str, page: &str) -> Vec<String> {
    let parse = |address: &str| url::Url::parse(address).ok().filter(|u| matches!(u.scheme(), "http" | "https"));
    let (named, page) = (parse(art), parse(page));
    let videos = [named.as_ref().and_then(thumbnail_video).map(String::from), page.as_ref().and_then(watched_video)];
    let mut out: Vec<String> = named.iter().map(|_| art.to_string()).collect();
    for id in videos.into_iter().flatten() {
        let valid = id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let thumbnail = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
        if valid && !out.contains(&thumbnail) {
            out.push(thumbnail);
        }
    }
    out
}

/// `hqdefault.jpg` is 4:3 with the video letterboxed inside it.
pub fn is_letterboxed(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| thumbnail_video(&u).is_some() && u.path().ends_with("/hqdefault.jpg") && u.query().is_none())
}

/// Decode, center-crop and blur. Slow: call off the UI thread. `None` for what cannot be decoded.
/// `letterboxed` cuts the black bars off a 4:3 picture of a 16:9 video.
pub fn decode(bytes: &[u8], letterboxed: bool) -> Option<Pictures> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    reader.limits(limits);
    let mut source = reader.decode().ok()?;
    if letterboxed && source.width() * 3 == source.height() * 4 {
        let height = source.width() * 9 / 16;
        source = source.crop_imm(0, (source.height() - height) / 2, source.width(), height);
    }
    let thumb = source.resize_to_fill(THUMB_SIDE, THUMB_SIDE, FilterType::Lanczos3).to_rgba8();
    let small = source.resize_to_fill(BACKDROP_SIDE, BACKDROP_SIDE, FilterType::Triangle).to_rgba8();
    let blurred = image::imageops::fast_blur(&small, BACKDROP_SIGMA);
    Some(Pictures { thumb: buffer(&thumb), backdrop: buffer(&blurred) })
}

#[derive(Debug, Clone, Default)]
pub struct Art {
    /// `file://` URI of the downloaded picture, for desktops.
    pub uri: Option<String>,
    pub pictures: Option<Arc<Pictures>>,
}

/// Least recently used last. A picture that is loading or has failed has an empty [`Art`], so
/// that it is not asked for again on every report from the page.
#[derive(Default)]
pub struct Cache {
    entries: Vec<(String, Art)>,
}

impl Cache {
    /// `true` when `url` is new and has to be fetched. `in_use` are the pictures of the players
    /// there are now: those are never dropped.
    pub fn claim(&mut self, url: &str, in_use: &[&str]) -> bool {
        if let Some(at) = self.entries.iter().position(|(u, _)| u == url) {
            let entry = self.entries.remove(at);
            self.entries.insert(0, entry);
            return false;
        }
        self.entries.insert(0, (url.to_string(), Art::default()));
        let mut spare = 0;
        self.entries.retain(|(u, _)| {
            u == url || in_use.contains(&u.as_str()) || {
                spare += 1;
                spare <= SPARE
            }
        });
        true
    }

    /// Store what was fetched; `false` if the picture has been dropped meanwhile.
    pub fn fill(&mut self, url: &str, art: Art) -> bool {
        self.entries.iter_mut().find(|(u, _)| u == url).map(|(_, slot)| *slot = art).is_some()
    }

    pub fn get(&self, url: &str) -> Art {
        self.entries.iter().find(|(u, _)| u == url).map(|(_, a)| a.clone()).unwrap_or_default()
    }

    /// The downloaded files that still belong to an entry.
    pub fn uris(&self) -> Vec<&str> {
        self.entries.iter().filter_map(|(_, a)| a.uri.as_deref()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        // Left half red, right half blue.
        let picture = RgbaImage::from_fn(width, height, |x, _| if x < width / 2 { [220, 0, 0, 255] } else { [0, 0, 220, 255] }.into());
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn decodes_into_a_square_thumbnail_and_a_blurred_backdrop() {
        let pictures = decode(&png(320, 180), false).unwrap();
        assert_eq!((pictures.thumb.width(), pictures.thumb.height()), (THUMB_SIDE, THUMB_SIDE));
        assert_eq!((pictures.backdrop.width(), pictures.backdrop.height()), (BACKDROP_SIDE, BACKDROP_SIDE));
        let row = (BACKDROP_SIDE * BACKDROP_SIDE / 2) as usize;
        let middle = pictures.backdrop.as_slice()[row + BACKDROP_SIDE as usize / 2];
        assert!(middle.r > 50 && middle.b > 50, "the edge is mixed: {middle:?}");
        let crisp = pictures.thumb.as_slice()[(THUMB_SIDE * THUMB_SIDE / 2) as usize + 10];
        assert!(crisp.r > 200 && crisp.b < 20, "the thumbnail is not blurred: {crisp:?}");
        assert!(decode(b"<svg/>", false).is_none());
    }

    #[test]
    fn letterbox_bars_are_cut_off() {
        let picture = RgbaImage::from_fn(480, 360, |_, y| if (45..315).contains(&y) { [220, 0, 0, 255] } else { [0, 0, 0, 255] }.into());
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
        let cut = decode(out.get_ref(), true).unwrap();
        assert!(cut.thumb.as_slice()[THUMB_SIDE as usize + 70].r > 200, "no bar at the top");
        assert!(decode(out.get_ref(), false).unwrap().thumb.as_slice()[THUMB_SIDE as usize + 70].r < 20);
        assert!(is_letterboxed("https://i.ytimg.com/vi/8CEkbJwdWCA/hqdefault.jpg"));
        assert!(!is_letterboxed("https://i.ytimg.com/vi/8CEkbJwdWCA/hqdefault.jpg?sqp=x"));
        assert!(!is_letterboxed("https://example.test/hqdefault.jpg"));
    }

    const THUMBNAIL: &str = "https://i.ytimg.com/vi/8CEkbJwdWCA/hqdefault.jpg";

    #[test]
    fn a_youtube_video_falls_back_to_its_jpeg_thumbnail() {
        let page = "https://www.youtube.com/watch?v=8CEkbJwdWCA&t=3";
        let named = "https://i.ytimg.com/vi/8CEkbJwdWCA/hqdefault.jpg?sqp=-oay&rs=AOn4";
        assert_eq!(candidates(named, page), [named, THUMBNAIL]);
        assert_eq!(candidates("", page), [THUMBNAIL], "metadata that has not arrived");
        assert_eq!(candidates("blob:https://www.youtube.com/1", page), [THUMBNAIL]);
        assert_eq!(candidates("", "https://youtu.be/8CEkbJwdWCA"), [THUMBNAIL]);
        // The miniplayer: the page names no video, the artwork does.
        assert_eq!(candidates(named, "https://www.youtube.com/"), [named, THUMBNAIL]);
        assert!(candidates("", "https://www.youtube.com/watch?v=../../x").is_empty());
        assert!(candidates("", "https://youtube.com.evil.test/watch?v=8CEkbJwdWCA").is_empty());
    }

    #[test]
    fn youtube_music_keeps_its_album_cover() {
        let cover = "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj";
        assert_eq!(candidates(cover, "https://music.youtube.com/watch?v=8CEkbJwdWCA"), [cover]);
        assert!(candidates("", "https://music.youtube.com/watch?v=8CEkbJwdWCA").is_empty());
    }

    #[test]
    fn a_picture_is_claimed_once() {
        let mut cache = Cache::default();
        assert!(cache.claim("a", &["a"]));
        assert!(!cache.claim("a", &["a"]), "loading: not fetched again on the next report");
        assert!(cache.fill("a", Art { uri: Some("file:///a".into()), pictures: None }));
        assert!(!cache.claim("a", &["a"]));
        assert_eq!(cache.get("a").uri.as_deref(), Some("file:///a"));
        assert_eq!(cache.uris(), ["file:///a"]);
    }

    #[test]
    fn old_pictures_are_dropped_but_not_those_in_use() {
        let mut cache = Cache::default();
        cache.claim("kept", &[]);
        for url in ["a", "b", "c", "d"] {
            cache.claim(url, &["kept", url]);
        }
        assert!(!cache.claim("kept", &["kept"]));
        assert!(!cache.claim("c", &["kept"]), "a recent one is spared");
        assert!(cache.claim("a", &["kept"]), "the oldest is gone");
        assert!(!cache.fill("zzz", Art::default()));
    }
}
