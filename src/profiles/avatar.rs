//! Custom profile pictures: `<profile>/avatar.png`, always a square RGBA PNG.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use image::{ImageFormat, ImageReader, Limits, RgbaImage, imageops::FilterType};

use super::{Profiles, write_atomic};

pub const FILE: &str = "avatar.png";
/// Side of the stored picture in pixels.
pub const SIZE: u32 = 256;
/// Refuse sources larger than this before decoding them.
const MAX_SOURCE_BYTES: u64 = 25 << 20;

/// Decode any PNG, JPEG or WebP, crop its centre to a square and scale it to `SIZE`.
pub fn square(bytes: &[u8]) -> Result<RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if !matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)) {
        bail!("This is not a PNG, JPEG or WebP image.");
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(512 << 20);
    reader.limits(limits);
    let picture = reader.decode().context("The image could not be read.")?;
    let (w, h) = (picture.width(), picture.height());
    if w == 0 || h == 0 {
        bail!("The image is empty.");
    }
    let side = w.min(h);
    let cropped = picture.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    Ok(cropped.resize_exact(SIZE, SIZE, FilterType::Lanczos3).to_rgba8())
}

fn encode(picture: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    picture.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

impl Profiles {
    pub fn avatar_path(&self, id: &str) -> PathBuf {
        self.dir(id).join(FILE)
    }

    /// Store `bytes` (any supported image) as the profile's picture.
    pub fn set_avatar_bytes(&self, id: &str, bytes: &[u8]) -> Result<()> {
        let png = encode(&square(bytes)?)?;
        let mut registry = self.registry();
        if !registry.profiles.iter().any(|p| p.id == id) {
            bail!("The profile no longer exists.");
        }
        write_atomic(&self.avatar_path(id), &png)?;
        registry.profiles.iter_mut().filter(|p| p.id == id).for_each(|p| p.custom_avatar = Some(FILE.into()));
        self.save(&registry)
    }

    /// Store the image file at `source` as the profile's picture.
    pub fn set_avatar_from(&self, id: &str, source: &Path) -> Result<()> {
        let size = std::fs::metadata(source).with_context(|| format!("cannot read {}", source.display()))?.len();
        if size > MAX_SOURCE_BYTES {
            bail!("The image is {} MiB; the limit is {} MiB.", size >> 20, MAX_SOURCE_BYTES >> 20);
        }
        self.set_avatar_bytes(id, &std::fs::read(source).with_context(|| format!("cannot read {}", source.display()))?)
    }

    /// Delete the picture; the preset avatar shows again.
    pub fn reset_avatar(&self, id: &str) -> Result<()> {
        let mut registry = self.registry();
        let profile = registry.profiles.iter_mut().find(|p| p.id == id).ok_or_else(|| anyhow!("The profile no longer exists."))?;
        profile.custom_avatar = None;
        match std::fs::remove_file(self.avatar_path(id)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("cannot delete the picture"),
        }
        self.save(&registry)
    }

    /// The stored picture, if the profile has one that can be read.
    pub fn load_avatar(&self, id: &str) -> Option<RgbaImage> {
        self.get(id)?.custom_avatar.as_ref()?;
        image::open(self.avatar_path(id)).ok().map(|i| i.to_rgba8())
    }

    /// The stored picture as a PNG `data:` URL, for the internal pages.
    pub fn avatar_data_url(&self, id: &str) -> Option<String> {
        self.get(id)?.custom_avatar.as_ref()?;
        let bytes = std::fs::read(self.avatar_path(id)).ok()?;
        use base64::Engine;
        Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn png(w: u32, h: u32, paint: impl Fn(u32, u32) -> Rgba<u8>) -> Vec<u8> {
        encode_any(&RgbaImage::from_fn(w, h, paint))
    }

    fn encode_any(img: &RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
        out
    }

    const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
    const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);

    #[test]
    fn wide_pictures_are_cropped_to_their_centre_square() {
        // 400x100: blue ends, red middle square of 100x100.
        let bytes = png(400, 100, |x, _| if (150..250).contains(&x) { RED } else { BLUE });
        let out = square(&bytes).unwrap();
        assert_eq!(out.dimensions(), (SIZE, SIZE));
        assert_eq!(*out.get_pixel(2, 2), RED);
        assert_eq!(*out.get_pixel(SIZE - 3, SIZE - 3), RED);
    }

    #[test]
    fn tall_and_tiny_pictures_become_squares_too() {
        let tall = square(&png(50, 300, |_, y| if (125..175).contains(&y) { RED } else { BLUE })).unwrap();
        assert_eq!(tall.dimensions(), (SIZE, SIZE));
        assert_eq!(*tall.get_pixel(128, 128), RED);
        assert_eq!(*tall.get_pixel(0, 0), RED);
        assert_eq!(square(&png(8, 8, |_, _| RED)).unwrap().dimensions(), (SIZE, SIZE));
    }

    #[test]
    fn non_images_are_refused() {
        assert!(square(b"definitely not an image").is_err());
        assert!(square(&[]).is_err());
        assert!(square(b"GIF89a\x01\x00\x01\x00\x00\x00\x00;").is_err());
    }

    #[test]
    fn a_picture_is_saved_loaded_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().to_path_buf());
        let work = profiles.create("Work", "💼", "").unwrap();
        assert!(work.custom_avatar.is_none() && profiles.load_avatar(&work.id).is_none());

        let source = dir.path().join("me.png");
        std::fs::write(&source, png(300, 200, |_, _| RED)).unwrap();
        profiles.set_avatar_from(&work.id, &source).unwrap();
        let saved = image::open(profiles.avatar_path(&work.id)).unwrap();
        assert_eq!((saved.width(), saved.height()), (SIZE, SIZE));
        assert_eq!(profiles.get(&work.id).unwrap().custom_avatar.as_deref(), Some(FILE));
        assert_eq!(*profiles.load_avatar(&work.id).unwrap().get_pixel(5, 5), RED);
        assert!(profiles.avatar_data_url(&work.id).unwrap().starts_with("data:image/png;base64,"));

        // Editing the profile keeps the picture; the registry survives a reopen.
        profiles.update(&work.id, "Job", "🚀", "").unwrap();
        assert!(Profiles::open(dir.path().into()).get(&work.id).unwrap().custom_avatar.is_some());

        profiles.reset_avatar(&work.id).unwrap();
        assert!(!profiles.avatar_path(&work.id).exists());
        let after = profiles.get(&work.id).unwrap();
        assert_eq!((after.custom_avatar, after.avatar.as_str()), (None, "🚀"));
        assert!(profiles.load_avatar(&work.id).is_none() && profiles.avatar_data_url(&work.id).is_none());
        profiles.reset_avatar(&work.id).unwrap(); // resetting twice is fine
    }

    #[test]
    fn a_bad_file_changes_nothing_and_a_missing_file_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().to_path_buf());
        let p = profiles.create("P", "", "").unwrap();
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"nope").unwrap();
        assert!(profiles.set_avatar_from(&p.id, &bad).is_err());
        assert!(profiles.set_avatar_from(&p.id, &dir.path().join("missing.png")).is_err());
        assert!(profiles.set_avatar_bytes("ghost", &png(4, 4, |_, _| RED)).is_err());
        assert!(profiles.get(&p.id).unwrap().custom_avatar.is_none() && !profiles.avatar_path(&p.id).exists());

        profiles.set_avatar_bytes(&p.id, &png(4, 4, |_, _| RED)).unwrap();
        std::fs::remove_file(profiles.avatar_path(&p.id)).unwrap();
        assert!(profiles.get(&p.id).unwrap().custom_avatar.is_none(), "the preset shows when the file is gone");
        assert!(profiles.load_avatar(&p.id).is_none());
    }
}
