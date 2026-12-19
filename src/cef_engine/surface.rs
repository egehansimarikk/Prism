//! From CEF's frames to textures Slint can draw.
//!
//! * Hardware path: CEF hands over a dmabuf for the duration of one callback.
//!   It is imported as an EGLImage and copied (on the GPU) into a texture of
//!   ours, in a context that shares objects with Slint's.
//! * Software path: CEF hands over pixels; only the damaged part is uploaded.
//! * Without OpenGL (Slint's software renderer) frames become pixel buffers.
//!
//! Each surface cycles through three textures, so the one Slint is drawing is
//! never the one being written.

use std::collections::HashMap;
use std::ffi::c_void;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use cef::{AcceleratedPaintInfo, ColorType, Rect};
use glow::HasContext;
use khronos_egl as egl;
use slint::{Rgba8Pixel, SharedPixelBuffer};

const RING: usize = 3;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_PLANE_ATTRS: [[i32; 5]; 3] = [
    // fd, offset, pitch, modifier low, modifier high
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
];
const DRM_FORMAT_ARGB8888: i32 = 0x3432_5241;
const DRM_FORMAT_ABGR8888: i32 = 0x3432_4241;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

type CreateImage = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type DestroyImage = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type ImageTargetTexture = unsafe extern "system" fn(u32, *mut c_void);

/// An OpenGL context that shares textures with Slint's, used on CEF's UI thread only.
pub struct Gl {
    egl: egl::DynamicInstance<egl::EGL1_4>,
    display: egl::Display,
    context: egl::Context,
    gl: glow::Context,
    create_image: Option<CreateImage>,
    destroy_image: Option<DestroyImage>,
    image_target: Option<ImageTargetTexture>,
    /// Textures of closed surfaces, deleted at the next frame.
    garbage: Mutex<Vec<glow::Texture>>,
}

// SAFETY: the context is made current on one thread only (CEF's UI thread, see
// `with_current`); EGL entry points themselves are thread-safe.
unsafe impl Send for Gl {}
unsafe impl Sync for Gl {}

/// One context per window: each window's renderer has textures of its own.
/// `None` = that window draws without OpenGL.
static GL: OnceLock<Mutex<HashMap<u32, Option<Arc<Gl>>>>> = OnceLock::new();

fn registry() -> MutexGuard<'static, HashMap<u32, Option<Arc<Gl>>>> {
    GL.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

pub fn gl(window: u32) -> Option<Arc<Gl>> {
    registry().get(&window).cloned().flatten()
}

pub fn any_gl() -> bool {
    registry().values().any(Option::is_some)
}

/// Create the context sharing with `window`'s. Call while Slint's context is current.
pub fn init_shared_context(window: u32) {
    registry().entry(window).or_insert_with(|| match Gl::from_current() {
        Ok(gl) => Some(Arc::new(gl)),
        Err(err) => {
            eprintln!("prism: no shared OpenGL context ({err}); pages are drawn from memory");
            None
        }
    });
}

/// Slint draws without OpenGL.
pub fn init_without_gl(window: u32) {
    registry().insert(window, None);
}

/// The window is closed; its context goes once the last of its surfaces has.
pub fn forget_window(window: u32) {
    registry().remove(&window);
}

impl Drop for Gl {
    fn drop(&mut self) {
        let _ = self.egl.destroy_context(self.display, self.context);
    }
}

impl Gl {
    fn from_current() -> Result<Self, String> {
        // SAFETY: loads the system's libEGL, which Slint already uses.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_4>::load_required() }.map_err(|e| e.to_string())?;
        let display = egl.get_current_display().ok_or("Slint does not render through EGL")?;
        let current = egl.get_current_context().ok_or("no current EGL context")?;
        let api = egl.query_api();
        let query = |attr| egl.query_context(display, current, attr).map_err(|e| e.to_string());
        let config_id = query(egl::CONFIG_ID)?;
        let client = query(egl::CONTEXT_CLIENT_TYPE)?;
        let major = query(egl::CONTEXT_CLIENT_VERSION)?;
        let config = egl
            .choose_first_config(display, &[egl::CONFIG_ID, config_id, egl::NONE])
            .map_err(|e| e.to_string())?
            .ok_or("Slint's EGL config was not found")?;
        let gles = client == egl::OPENGL_ES_API as i32;
        egl.bind_api(if gles { egl::OPENGL_ES_API } else { egl::OPENGL_API }).map_err(|e| e.to_string())?;
        let attributes: &[i32] = if gles { &[egl::CONTEXT_CLIENT_VERSION, major.max(3), egl::NONE] } else { &[egl::NONE] };
        let context = egl.create_context(display, config, Some(current), attributes).map_err(|e| e.to_string());
        let _ = egl.bind_api(api);
        let context = context?;
        let load = |name: &str| egl.get_proc_address(name).map_or(std::ptr::null(), |f| f as *const c_void);
        // SAFETY: the loader belongs to the display the contexts live on; the
        // signatures are those of the named extensions.
        let (gl, create_image, destroy_image, image_target) = unsafe {
            (
                glow::Context::from_loader_function(load),
                egl.get_proc_address("eglCreateImageKHR").map(|f| std::mem::transmute::<extern "system" fn(), CreateImage>(f)),
                egl.get_proc_address("eglDestroyImageKHR").map(|f| std::mem::transmute::<extern "system" fn(), DestroyImage>(f)),
                egl.get_proc_address("glEGLImageTargetTexture2DOES")
                    .map(|f| std::mem::transmute::<extern "system" fn(), ImageTargetTexture>(f)),
            )
        };
        Ok(Self { egl, display, context, gl, create_image, destroy_image, image_target, garbage: Mutex::default() })
    }

    /// Run `f` with the context current. CEF's UI thread only.
    fn with_current<T>(&self, f: impl FnOnce(&glow::Context) -> T) -> Option<T> {
        if self.egl.get_current_context() != Some(self.context) {
            self.egl.make_current(self.display, None, None, Some(self.context)).ok()?;
        }
        if let Ok(mut garbage) = self.garbage.lock() {
            for texture in garbage.drain(..) {
                // SAFETY: the context is current and nothing refers to the texture any more.
                unsafe { self.gl.delete_texture(texture) };
            }
        }
        Some(f(&self.gl))
    }

    /// Wrap a dmabuf in an EGLImage.
    unsafe fn import(&self, info: &AcceleratedPaintInfo) -> Option<*mut c_void> {
        let format = match info.format {
            ColorType::BGRA_8888 => DRM_FORMAT_ARGB8888,
            ColorType::RGBA_8888 => DRM_FORMAT_ABGR8888,
            _ => return None,
        };
        let planes = info.planes.get(..usize::try_from(info.plane_count).ok()?)?;
        if planes.is_empty() || planes.len() > EGL_PLANE_ATTRS.len() {
            return None;
        }
        let mut attributes = vec![
            egl::WIDTH,
            info.extra.coded_size.width,
            egl::HEIGHT,
            info.extra.coded_size.height,
            EGL_LINUX_DRM_FOURCC_EXT,
            format,
        ];
        for (plane, names) in planes.iter().zip(EGL_PLANE_ATTRS) {
            attributes.extend([names[0], plane.fd, names[1], plane.offset as i32, names[2], plane.stride as i32]);
            if info.modifier != DRM_FORMAT_MOD_INVALID {
                attributes.extend([names[3], info.modifier as u32 as i32, names[4], (info.modifier >> 32) as i32]);
            }
        }
        attributes.push(egl::NONE);
        let create = self.create_image?;
        let image = unsafe {
            create(self.display.as_ptr(), std::ptr::null_mut(), EGL_LINUX_DMA_BUF_EXT, std::ptr::null_mut(), attributes.as_ptr())
        };
        (!image.is_null()).then_some(image)
    }
}

/// The newest frame of a surface.
#[derive(Clone)]
pub enum Frame {
    Texture { id: NonZeroU32, width: u32, height: u32 },
    Pixels(SharedPixelBuffer<Rgba8Pixel>),
}

impl Frame {
    pub fn image(&self) -> slint::Image {
        match self {
            // SAFETY: the texture belongs to a context sharing with Slint's and
            // lives until its surface is dropped, after the UI let go of the image.
            Frame::Texture { id, width, height } => unsafe {
                slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(*id, (*width, *height).into()).build()
            },
            Frame::Pixels(buffer) => slint::Image::from_rgba8(buffer.clone()),
        }
    }
}

#[derive(Default)]
struct Slot {
    texture: Option<glow::Texture>,
    width: i32,
    height: i32,
    /// Channel order is swapped by a texture swizzle (software frames are BGRA).
    swizzled: bool,
    /// What changed since this slot was last written.
    damage: Option<Rect>,
}

#[derive(Default)]
struct State {
    /// The window that draws this surface, and the context its textures are in.
    window: u32,
    owner: Option<Arc<Gl>>,
    slots: [Slot; RING],
    next: usize,
    frame: Option<Frame>,
    /// A navigation has just committed. Until the page paints, Chromium may send a blank white
    /// frame (its base colour); such frames wait in `pending` and `frame` stays as it is.
    holding: bool,
    /// The hold keeps back every frame, not just blank ones, until [`Surface::settle`] or
    /// [`Surface::flush`]: a frame of a page that is on its way in can still be in the browser's own
    /// (light) colour scheme, which no pixel test tells from a page that really looks like that.
    settling: bool,
    /// The hold began with the navigation and the page has not committed yet; see
    /// [`Surface::hold_navigation`].
    precommit: bool,
    /// The page painted while the hold was settling (see [`Surface::release`]).
    painted: bool,
    /// What was kept back in `pending` is a blank white frame.
    pending_blank: bool,
    /// Which navigation `holding` belongs to, so a late timer cannot end the next one's hold.
    epoch: u64,
    pending: Option<Frame>,
}

#[derive(Default, Clone)]
pub struct Surface(Arc<Mutex<State>>);

fn union(a: Option<Rect>, b: &Rect) -> Rect {
    let Some(a) = a else { return b.clone() };
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect { x, y, width: (a.x + a.width).max(b.x + b.width) - x, height: (a.y + a.height).max(b.y + b.height) - y }
}

/// `rect` inside a `width`×`height` frame.
fn clip(rect: &Rect, width: i32, height: i32) -> Rect {
    let x = rect.x.clamp(0, width);
    let y = rect.y.clamp(0, height);
    Rect { x, y, width: (rect.x + rect.width).clamp(x, width) - x, height: (rect.y + rect.height).clamp(y, height) - y }
}

/// Give `slot` a texture of the right size; true if it is new (its content is undefined).
unsafe fn prepare(gl: &glow::Context, slot: &mut Slot, width: i32, height: i32, swizzled: bool) -> Option<bool> {
    unsafe {
        let fresh = slot.texture.is_none() || slot.width != width || slot.height != height || slot.swizzled != swizzled;
        let texture = match slot.texture {
            Some(t) => t,
            None => *slot.texture.insert(gl.create_texture().ok()?),
        };
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        if fresh {
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                width,
                height,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            for (name, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_SWIZZLE_R, if swizzled { glow::BLUE } else { glow::RED }),
                (glow::TEXTURE_SWIZZLE_B, if swizzled { glow::RED } else { glow::BLUE }),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
            }
            (slot.width, slot.height, slot.swizzled) = (width, height, swizzled);
        }
        Some(fresh)
    }
}

/// Where a frame is sampled to tell Chromium's blank placeholder from a page: the middle and
/// four points near the corners.
fn sample_points(width: i32, height: i32) -> [(i32, i32); 5] {
    let (x, y) = ((width - 3).max(0), (height - 3).max(0));
    [(width / 2, height / 2), (2.min(x), 2.min(y)), (x, 2.min(y)), (2.min(x), y), (x, y)]
}

/// Opaque white at every sample point: the base colour Chromium fills a view with before its page
/// has painted (a page that is white all over looks the same, so this only says "may be blank").
fn is_blank(pixels: &[u8], width: i32, height: i32) -> bool {
    sample_points(width, height).iter().all(|&(x, y)| {
        let at = (y as usize * width as usize + x as usize) * 4;
        pixels.get(at..at + 4) == Some(&[0xff; 4][..])
    })
}

impl State {
    /// `frame` is the newest one: show it, or, while a navigation is waiting for its page to
    /// paint, keep a blank one back so that the previous page stays on screen. A settling hold
    /// keeps back whatever arrives.
    fn present(&mut self, frame: Frame, blank: bool) {
        if self.holding && (blank || self.settling) {
            if matches!(frame, Frame::Texture { .. }) {
                // The slot was just published; the held frame is written again by the next one.
                self.next = (self.next + RING - 1) % RING;
            }
            self.pending = Some(frame);
            self.pending_blank = blank;
        } else {
            self.holding = false;
            self.pending = None;
            self.frame = Some(frame);
        }
    }

    /// Start holding; the number tells later timers whether they still belong to this hold.
    fn begin(&mut self, settle: bool, precommit: bool) -> u64 {
        self.holding = true;
        self.settling = settle;
        self.precommit = precommit;
        self.painted = false;
        self.pending = None;
        self.pending_blank = false;
        self.epoch += 1;
        self.epoch
    }

    /// Stop holding and show the newest frame that was kept back; true if the picture changed.
    fn end(&mut self) -> bool {
        self.holding = false;
        self.settling = false;
        self.precommit = false;
        let Some(frame) = self.pending.take() else { return false };
        if matches!(frame, Frame::Texture { .. }) {
            self.next = (self.next + 1) % RING;
        }
        self.frame = Some(frame);
        true
    }

    /// Hand the textures back to the context they belong to.
    fn release(&mut self) {
        if let Some(gl) = self.owner.take()
            && let Ok(mut garbage) = gl.garbage.lock()
        {
            garbage.extend(self.slots.iter_mut().filter_map(|s| s.texture.take()));
        }
        self.slots = Default::default();
        self.next = 0;
        self.pending = None;
    }

    /// The context to draw with now.
    fn context(&mut self) -> Option<Arc<Gl>> {
        let current = gl(self.window);
        if current.as_ref().map(Arc::as_ptr) != self.owner.as_ref().map(Arc::as_ptr) {
            self.release();
            self.owner.clone_from(&current);
        }
        current
    }
}

impl Surface {
    pub fn for_window(window: u32) -> Self {
        let surface = Self::default();
        surface.set_window(window);
        surface
    }

    /// The page moved to another window.
    pub fn set_window(&self, window: u32) {
        if let Ok(mut state) = self.0.lock()
            && state.window != window
        {
            state.release();
            state.frame = None;
            state.holding = false;
            state.settling = false;
            state.precommit = false;
            state.window = window;
        }
    }

    pub fn frame(&self) -> Option<Frame> {
        self.0.lock().ok()?.frame.clone()
    }

    /// Forget the current frame (a closed drop-down list, a sleeping tab).
    pub fn clear(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.frame = None;
            state.holding = false;
            state.settling = false;
            state.precommit = false;
            state.pending = None;
        }
    }

    /// A navigation committed. Until the new page paints, a blank frame does not replace what is
    /// on screen (Chromium sends one in its base colour, white, which flashes in front of a dark
    /// page). With `settle`, no frame does until [`Surface::settle`] or [`Surface::flush`]: the new
    /// page can paint once in the browser's own colour scheme before the emulated one reaches it.
    /// Returns the number to give them when waiting must end by itself.
    pub fn hold(&self, settle: bool) -> u64 {
        let Ok(mut state) = self.0.lock() else { return 0 };
        state.begin(settle, false)
    }

    /// A navigation to another document has begun. Everything the view draws from now on is held
    /// back until the page commits (which calls [`Surface::hold`] again) or [`Surface::end_navigation`]
    /// says that it never will: a page that is being created for it can paint, in the wrong colour
    /// scheme, well before that.
    pub fn hold_navigation(&self) -> u64 {
        let Ok(mut state) = self.0.lock() else { return 0 };
        state.begin(true, true)
    }

    /// The navigation ended without a commit (a download, a cancelled load, an error page): show
    /// what was kept back. Does nothing once the page has committed.
    pub fn end_navigation(&self) -> bool {
        let Ok(mut state) = self.0.lock() else { return false };
        state.precommit && state.end()
    }

    /// Stop holding and show the newest frame that was kept back. With `epoch`, only if it is
    /// still the navigation that asked. True if the picture changed.
    pub fn flush(&self, epoch: Option<u64>) -> bool {
        let Ok(mut state) = self.0.lock() else { return false };
        if epoch.is_some_and(|e| e != state.epoch) {
            return false;
        }
        state.end()
    }

    /// The page has the right colour scheme from here on, so frames are no longer wrong just for
    /// arriving. The newest one is shown, unless it is a blank white one and the page has not painted
    /// yet: then the hold goes on as a plain one.
    pub fn settle(&self, epoch: u64) -> bool {
        let Ok(mut state) = self.0.lock() else { return false };
        if epoch != state.epoch || !state.settling {
            return false;
        }
        state.settling = false;
        if state.painted || state.pending.is_some() && !state.pending_blank { state.end() } else { false }
    }

    /// The page has painted. Ends a plain hold like [`Surface::flush`]; a settling hold goes on, as
    /// a first paint says nothing about which colour scheme it was in.
    pub fn release(&self) -> bool {
        let Ok(mut state) = self.0.lock() else { return false };
        if state.settling {
            state.painted = true;
            return false;
        }
        state.end()
    }

    /// Software frame: `pixels` is premultiplied BGRA, `width`×`height`.
    pub fn paint(&self, pixels: &[u8], width: i32, height: i32, dirty: &[Rect]) {
        if width <= 0 || height <= 0 {
            return;
        }
        let Ok(mut state) = self.0.lock() else { return };
        let state = &mut *state;
        let blank = state.holding && is_blank(pixels, width, height);
        let uploaded =
            state.context().and_then(|gl| gl.with_current(|gl| unsafe { upload(gl, state, pixels, width, height, dirty) }).flatten());
        let frame = uploaded.unwrap_or_else(|| {
            let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
            for (out, bgra) in buffer.make_mut_slice().iter_mut().zip(pixels.as_chunks::<4>().0) {
                *out = Rgba8Pixel { r: bgra[2], g: bgra[1], b: bgra[0], a: bgra[3] };
            }
            Frame::Pixels(buffer)
        });
        state.present(frame, blank);
    }

    /// Hardware frame. False if the dmabuf cannot be used on this system.
    pub fn paint_accelerated(&self, info: &AcceleratedPaintInfo) -> bool {
        let Ok(mut state) = self.0.lock() else { return false };
        let state = &mut *state;
        // A window that is still setting up has no context yet: skip its frame.
        let Some(shared) = state.context() else { return !registry().contains_key(&state.window) };
        let (Some(target), Some(destroy)) = (shared.image_target, shared.destroy_image) else { return false };
        let (width, height) = (info.extra.visible_rect.width, info.extra.visible_rect.height);
        if width <= 0 || height <= 0 {
            return true;
        }
        let mut blank = false;
        let frame = shared.with_current(|gl| unsafe {
            let image = shared.import(info)?;
            let source = gl.create_texture().ok();
            let copied = source.and_then(|source| {
                gl.bind_texture(glow::TEXTURE_2D, Some(source));
                target(glow::TEXTURE_2D, image);
                let framebuffer = gl.create_framebuffer().ok()?;
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
                gl.framebuffer_texture_2d(glow::READ_FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(source), 0);
                let complete = gl.check_framebuffer_status(glow::READ_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
                let frame = if complete {
                    // Looked at before the copy, while the dmabuf is still the read framebuffer.
                    blank = state.holding && {
                        let (x, y) = (info.extra.visible_rect.x, info.extra.visible_rect.y);
                        sample_points(width, height).iter().all(|&(sx, sy)| {
                            let mut pixel = [0u8; 4];
                            gl.read_pixels(x + sx, y + sy, 1, 1, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut pixel)));
                            pixel == [0xff; 4]
                        })
                    };
                    let index = state.next;
                    prepare(gl, &mut state.slots[index], width, height, false).map(|_| {
                        let (x, y) = (info.extra.visible_rect.x, info.extra.visible_rect.y);
                        gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, x, y, width, height);
                        // CEF takes the dmabuf back when this callback returns.
                        gl.finish();
                        publish(state)
                    })
                } else {
                    None
                };
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.delete_framebuffer(framebuffer);
                frame.flatten()
            });
            if let Some(source) = source {
                gl.delete_texture(source);
            }
            destroy(shared.display.as_ptr(), image);
            copied
        });
        match frame.flatten() {
            Some(frame) => {
                state.present(frame, blank);
                true
            }
            None => false,
        }
    }
}

/// The slot just written becomes the frame to show; the oldest one is next.
fn publish(state: &mut State) -> Option<Frame> {
    let slot = &mut state.slots[state.next];
    slot.damage = None;
    let frame = Frame::Texture { id: slot.texture?.0, width: slot.width as u32, height: slot.height as u32 };
    state.next = (state.next + 1) % RING;
    Some(frame)
}

unsafe fn upload(gl: &glow::Context, state: &mut State, pixels: &[u8], width: i32, height: i32, dirty: &[Rect]) -> Option<Frame> {
    for slot in &mut state.slots {
        for rect in dirty {
            slot.damage = Some(union(slot.damage.take(), rect));
        }
    }
    let index = state.next;
    unsafe {
        let fresh = prepare(gl, &mut state.slots[index], width, height, true)?;
        let full = Rect { x: 0, y: 0, width, height };
        let rect = if fresh { full } else { clip(state.slots[index].damage.as_ref().unwrap_or(&full), width, height) };
        if rect.width > 0 && rect.height > 0 {
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, width);
            let start = ((rect.y as usize) * (width as usize) + rect.x as usize) * 4;
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(pixels.get(start..)),
            );
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            gl.finish();
        }
        publish(state)
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn damage_accumulates_and_stays_inside_the_frame() {
        let a = union(None, &rect(10, 10, 5, 5));
        let b = union(Some(a), &rect(0, 12, 4, 10));
        assert_eq!((b.x, b.y, b.width, b.height), (0, 10, 15, 12));
        let c = clip(&rect(-5, 90, 20, 20), 100, 100);
        assert_eq!((c.x, c.y, c.width, c.height), (0, 90, 15, 10));
    }

    #[test]
    fn software_frames_without_gl_become_rgba_pixels() {
        let surface = Surface::default();
        surface.paint(&[1, 2, 3, 255, 4, 5, 6, 255], 2, 1, &[]);
        let Some(Frame::Pixels(p)) = surface.frame() else { panic!("expected pixels") };
        assert_eq!((p.as_slice()[0].r, p.as_slice()[0].g, p.as_slice()[0].b), (3, 2, 1));
        surface.clear();
        assert!(surface.frame().is_none());
    }

    fn solid(value: u8) -> Vec<u8> {
        vec![value; 10 * 10 * 4]
    }

    fn first_pixel(surface: &Surface) -> Option<u8> {
        match surface.frame()? {
            Frame::Pixels(p) => Some(p.as_slice()[0].r),
            Frame::Texture { .. } => None,
        }
    }

    #[test]
    fn a_blank_frame_does_not_replace_the_page_while_a_navigation_waits() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let epoch = surface.hold(false);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18), "the previous frame stays");
        // The new page's own frame ends the wait at once, however it looks.
        surface.paint(&solid(0x20), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x20));
        assert!(!surface.flush(Some(epoch)), "nothing was kept back");
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0xff), "a white page is shown once the wait is over");
    }

    #[test]
    fn a_white_page_is_shown_once_it_has_painted() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        surface.hold(false);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.flush(None), "first paint publishes what was kept back");
        assert_eq!(first_pixel(&surface), Some(0xff));
    }

    #[test]
    fn the_timer_of_an_earlier_navigation_does_not_end_the_current_wait() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let earlier = surface.hold(false);
        let current = surface.hold(false);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert!(!surface.flush(Some(earlier)));
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.flush(Some(current)));
        assert_eq!(first_pixel(&surface), Some(0xff));
    }

    #[test]
    fn a_page_without_a_frame_yet_shows_nothing_rather_than_a_blank_one() {
        let surface = Surface::default();
        surface.hold(false);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert!(surface.frame().is_none(), "the window's own background shows through");
        assert!(surface.flush(None));
        assert_eq!(first_pixel(&surface), Some(0xff));
    }

    #[test]
    fn a_restored_page_is_kept_back_whatever_it_looks_like_until_it_settles() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let epoch = surface.hold(true);
        // The page in the wrong colour scheme: light, but not the blank white of a placeholder.
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18), "the previous frame stays");
        // The right one follows; it does not end the wait either, the newest is kept.
        surface.paint(&solid(0x0d), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.flush(Some(epoch)));
        assert_eq!(first_pixel(&surface), Some(0x0d), "the newest frame is shown, not the first");
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0xf6), "the wait is over");
    }

    #[test]
    fn nothing_of_a_page_on_its_way_in_is_shown_before_it_commits_or_after_until_it_has_settled() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        surface.hold_navigation();
        // The page that is being created paints in the wrong colour scheme before it commits.
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18), "the page on screen stays");
        // The commit starts a hold of its own; what was kept back is not shown any more.
        let epoch = surface.hold(true);
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18));
        surface.paint(&solid(0x0d), 10, 10, &[]);
        assert!(surface.settle(epoch));
        assert_eq!(first_pixel(&surface), Some(0x0d), "the newest frame, in the right scheme");
    }

    #[test]
    fn settling_does_not_show_a_blank_frame_of_a_page_that_has_not_painted() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let epoch = surface.hold(true);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert!(!surface.settle(epoch), "white may be the placeholder");
        assert_eq!(first_pixel(&surface), Some(0x18));
        // From here on it is a plain hold: the page's own first frame is shown at once.
        surface.paint(&solid(0x20), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x20));
    }

    #[test]
    fn settling_shows_a_white_page_once_it_has_painted() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let epoch = surface.hold(true);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert!(!surface.release(), "a first paint alone does not end a settling hold");
        assert!(surface.settle(epoch), "but it makes white a page");
        assert_eq!(first_pixel(&surface), Some(0xff));
    }

    #[test]
    fn a_stale_settle_does_nothing() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let earlier = surface.hold(true);
        let current = surface.hold(true);
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert!(!surface.settle(earlier));
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.settle(current));
    }

    #[test]
    fn a_navigation_that_never_commits_shows_what_was_held() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        surface.hold_navigation();
        surface.paint(&solid(0x19), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.end_navigation());
        assert_eq!(first_pixel(&surface), Some(0x19));
        surface.paint(&solid(0x1a), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0x1a), "the hold is over");
    }

    #[test]
    fn the_end_of_a_load_does_not_end_the_hold_of_a_page_that_committed() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        surface.hold_navigation();
        let epoch = surface.hold(true);
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert!(!surface.end_navigation(), "a fast page is loaded before its scheme is back");
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.flush(Some(epoch)));
    }

    #[test]
    fn a_first_paint_does_not_end_a_settling_hold_but_ends_a_plain_one() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        surface.hold(true);
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert!(!surface.release(), "first paint says nothing about the colour scheme");
        assert_eq!(first_pixel(&surface), Some(0x18));
        surface.hold(false);
        surface.paint(&solid(0xff), 10, 10, &[]);
        assert!(surface.release());
        assert_eq!(first_pixel(&surface), Some(0xff));
    }

    #[test]
    fn the_timer_of_an_earlier_navigation_does_not_end_a_settling_hold() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        let earlier = surface.hold(false);
        let current = surface.hold(true);
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert!(!surface.flush(Some(earlier)));
        assert_eq!(first_pixel(&surface), Some(0x18));
        assert!(surface.flush(Some(current)));
        assert_eq!(first_pixel(&surface), Some(0xf6));
    }

    #[test]
    fn a_plain_hold_still_shows_a_page_that_is_not_blank_at_once() {
        let surface = Surface::default();
        surface.paint(&solid(0x18), 10, 10, &[]);
        surface.hold(false);
        surface.paint(&solid(0xf6), 10, 10, &[]);
        assert_eq!(first_pixel(&surface), Some(0xf6), "normal navigations are not slowed down");
    }
}
