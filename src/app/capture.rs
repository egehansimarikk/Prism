//! Screenshots, PDF, saved pages and reader mode: everything made from a page.

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Context as _;
use base64::Engine as _;
use cef::*;
use image::RgbaImage;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{App, notify_error, on_ui_thread, stitch};
use crate::cef_engine::{View, cdp};
use crate::downloads::safe_name;
use crate::services;
use crate::system::{clipboard, desktop};

/// Chromium refuses taller images.
const MAX_SHOT: f64 = 16_000.0;
const ARTICLES: usize = 20;

static READER: Mutex<(u32, Vec<(u32, Value)>)> = Mutex::new((0, Vec::new()));

/// The article behind `prism://reader/?id=…`.
pub fn article(id: u32) -> Option<Value> {
    READER.lock().ok()?.1.iter().find(|(n, _)| *n == id).map(|(_, a)| a.clone())
}

fn remember_article(article: Value) -> u32 {
    let mut reader = READER.lock().unwrap_or_else(|e| e.into_inner());
    reader.0 += 1;
    let id = reader.0;
    reader.1.push((id, article));
    if reader.1.len() > ARTICLES {
        reader.1.remove(0);
    }
    id
}

async fn choose_file(title: &str, name: String, kind: (&str, &str)) -> Option<PathBuf> {
    let dir = services::get().config().downloads.download_dir.clone();
    let file = rfd::AsyncFileDialog::new()
        .set_title(title)
        .set_directory(dir)
        .set_file_name(format!("{name}.{}", kind.1))
        .add_filter(kind.0, &[kind.1])
        .save_file()
        .await?;
    Some(file.path().to_path_buf())
}

fn saved(what: &str, path: PathBuf) {
    let message = format!("{what} saved as {}.", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    on_ui_thread(move |app| app.toast_with(&message, "Open", move |_| desktop::open_path(&path)));
}

async fn call(view: &View, method: &str, params: Value) -> anyhow::Result<Value> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    cdp::call(view, None, method, params, move |reply| drop(tx.send(reply)));
    rx.await?.map_err(anyhow::Error::msg)
}

/// Where the scrolling container stands, in CSS pixels of the window (see `scroller.js`).
#[derive(Deserialize)]
struct Spot {
    y: f64,
    max: f64,
    x: f64,
    top: f64,
    w: f64,
    h: f64,
    /// Width of the window, to tell how many pixels a CSS pixel is.
    vw: f64,
}

/// Run one step of `scroller.js`.
async fn scroller(view: &View, op: &str, top: f64) -> anyhow::Result<Option<Spot>> {
    let params = json!({ "expression": format!("({})({op:?}, {top})", include_str!("scroller.js")), "awaitPromise": true, "returnByValue": true });
    let reply = call(view, "Runtime.evaluate", params).await?;
    if let Some(error) = reply.get("exceptionDetails") {
        anyhow::bail!("the page could not be scrolled: {}", error["exception"]["description"].as_str().unwrap_or("script error"));
    }
    Ok(serde_json::from_value(reply["result"]["value"].clone()).ok())
}

/// What the window shows right now.
async fn window_picture(view: &View) -> anyhow::Result<RgbaImage> {
    let reply = call(view, "Page.captureScreenshot", json!({ "format": "png" })).await?;
    let png = base64::engine::general_purpose::STANDARD.decode(reply["data"].as_str().unwrap_or_default())?;
    Ok(image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.to_rgba8())
}

/// What the window shows, as a PNG.
async fn capture_window(view: &View) -> anyhow::Result<Vec<u8>> {
    let reply = call(view, "Page.captureScreenshot", json!({ "format": "png" })).await?;
    Ok(base64::engine::general_purpose::STANDARD.decode(reply["data"].as_str().unwrap_or_default())?)
}

/// The whole page, made by scrolling it and taking a picture at each stop.
///
/// Chromium's own capture beyond the window (`captureBeyondViewport`) repeats
/// the first window's worth of pixels down the image when the view is drawn off
/// screen, so it cannot be used here.
async fn capture_page(view: &View) -> anyhow::Result<Vec<u8>> {
    scroller(view, "begin", 0.0).await?.context("the page cannot be scrolled")?;
    let pictures = take_pictures(view).await;
    // Whatever happened, the reader's place is given back.
    let _ = scroller(view, "end", 0.0).await;
    let (pieces, scrolled, scale, header, footer) = pictures?;
    tokio::task::spawn_blocking(move || {
        let image = stitch::stitch(&pieces, &scrolled, scale, header.as_ref(), footer.as_ref(), MAX_SHOT as u32).context("there is nothing to save")?;
        let mut png = Vec::new();
        image.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
        Ok(png)
    })
    .await?
}

type Pictures = (Vec<RgbaImage>, Vec<f64>, f64, Option<RgbaImage>, Option<RgbaImage>);

async fn take_pictures(view: &View) -> anyhow::Result<Pictures> {
    let (mut pieces, mut scrolled): (Vec<RgbaImage>, Vec<f64>) = (Vec::new(), Vec::new());
    let (mut scale, mut header, mut footer) = (1.0, None, None);
    let mut target = 0.0;
    let mut rows = 0;
    loop {
        // Moves the page and waits until it has been drawn; the first stop is the top.
        let Some(spot) = scroller(view, "scroll", target).await? else { break };
        // Not moving means the end (or a container that is not the one scrolling): never repeat a picture.
        if !stitch::advanced(scrolled.last().copied(), spot.y) {
            break;
        }
        // The compositor hands over the frame after the one the page reported.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let window = window_picture(view).await?;
        if pieces.is_empty() {
            scale = f64::from(window.width()) / spot.vw.max(1.0);
        }
        let px = |css: f64| (css * scale).round().max(0.0) as u32;
        let (x, w) = (px(spot.x).min(window.width()), px(spot.w));
        let (top, h) = (px(spot.top).min(window.height()), px(spot.h));
        let (w, h) = (w.min(window.width() - x), h.min(window.height() - top));
        if w == 0 || h == 0 {
            anyhow::bail!("the page has nothing to show");
        }
        if pieces.is_empty() {
            rows = h;
            // What does not scroll with the content: the bars around the container.
            if top > 0 {
                header = Some(image::imageops::crop_imm(&window, x, 0, w, top).to_image());
            }
            if top + h < window.height() {
                footer = Some(image::imageops::crop_imm(&window, x, top + h, w, window.height() - top - h).to_image());
            }
        }
        if h != rows {
            // The container changed size under us; what we have is consistent, so stop here.
            break;
        }
        pieces.push(image::imageops::crop_imm(&window, x, top, w, h).to_image());
        scrolled.push(spot.y);
        let drawn: u32 = stitch::plan(&scrolled, rows, scale, u32::MAX).1;
        if stitch::is_end(spot.y, spot.max) || pieces.len() >= stitch::MAX_PIECES || drawn >= MAX_SHOT as u32 {
            break;
        }
        target = stitch::next_stop(spot.y, spot.h);
    }
    Ok((pieces, scrolled, scale, header, footer))
}

wrap_pdf_print_callback! {
    struct Printed {
        path: PathBuf,
    }

    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, _path: Option<&CefString>, ok: i32) {
            if ok == 1 {
                saved("PDF", self.path.clone());
            } else {
                notify_error("The page could not be saved as PDF.".into());
            }
        }
    }
}

// A picture on a page, on its way to the clipboard.
wrap_download_image_callback! {
    struct ImageCopied;

    impl DownloadImageCallback {
        fn on_download_image_finished(&self, _url: Option<&CefString>, _status: i32, image: Option<&mut Image>) {
            let png = image.and_then(|image| {
                let (mut width, mut height) = (0, 0);
                let data = image.as_png(1.0, 1, Some(&mut width), Some(&mut height))?;
                let mut out = vec![0u8; data.size()];
                let read = data.data(Some(&mut out), 0);
                out.truncate(read);
                Some(out)
            });
            match png.filter(|p| !p.is_empty()) {
                Some(png) => {
                    clipboard::copy_png(png);
                    on_ui_thread(|app| app.toast("Image copied."));
                }
                None => notify_error("The image could not be copied.".into()),
            }
        }
    }
}

impl App {
    fn page_name(&self) -> String {
        safe_name(&self.strip.borrow().active_tab().map(|t| t.label()).unwrap_or_default())
    }

    pub(super) fn screenshot(&self, whole: bool, save: bool) {
        self.close_popover();
        let Some(view) = self.active_view() else { return };
        let name = self.page_name();
        self.services.runtime.spawn(async move {
            let png = match if whole { capture_page(&view).await } else { capture_window(&view).await } {
                Ok(png) => png,
                Err(err) => return notify_error(format!("The screenshot failed: {err:#}")),
            };
            if !save {
                clipboard::copy_png(png);
                on_ui_thread(|app| app.toast("Screenshot copied."));
            } else if let Some(path) = choose_file("Save screenshot", name, ("PNG image", "png")).await {
                match std::fs::write(&path, png) {
                    Ok(()) => saved("Screenshot", path),
                    Err(err) => notify_error(format!("The screenshot was not saved: {err}")),
                }
            }
        });
    }

    pub(super) fn copy_image(&self, view: &View, url: &str) {
        let url = url.to_string();
        view.with_host(move |_, host| host.download_image(Some(&url.as_str().into()), 0, 0, 0, Some(&mut ImageCopied::new())));
    }

    pub(super) fn print_pdf(&self, paper: i32, landscape: bool, margin: i32) {
        self.close_popover();
        let Some(view) = self.active_view() else { return };
        let name = self.page_name();
        // Inches.
        let (width, height) = match paper {
            1 => (8.5, 11.0),
            2 => (11.69, 16.54),
            3 => (5.83, 8.27),
            _ => (8.27, 11.69),
        };
        let border = [0.4, 0.2, 0.0][margin.clamp(0, 2) as usize];
        self.services.runtime.spawn(async move {
            let Some(path) = choose_file("Save as PDF", name, ("PDF document", "pdf")).await else { return };
            view.with_host(move |_, host| {
                let settings = PdfPrintSettings {
                    landscape: i32::from(landscape),
                    print_background: 1,
                    paper_width: width,
                    paper_height: height,
                    margin_type: PdfPrintMarginType::CUSTOM,
                    margin_top: border,
                    margin_right: border,
                    margin_bottom: border,
                    margin_left: border,
                    generate_tagged_pdf: 1,
                    ..Default::default()
                };
                let target = path.to_string_lossy().into_owned();
                host.print_to_pdf(Some(&target.as_str().into()), Some(&settings), Some(&mut Printed::new(path)));
            });
        });
    }

    /// One file with everything the page needs (MHTML).
    pub(super) fn save_page(&self) {
        let Some(view) = self.active_view() else { return };
        let name = self.page_name();
        self.services.runtime.spawn(async move {
            let data = match call(&view, "Page.captureSnapshot", json!({ "format": "mhtml" })).await {
                Ok(reply) => reply["data"].as_str().unwrap_or_default().to_string(),
                Err(err) => return notify_error(format!("The page could not be saved: {err:#}")),
            };
            if let Some(path) = choose_file("Save page", name, ("Web page, complete", "mhtml")).await {
                match std::fs::write(&path, data) {
                    Ok(()) => saved("Page", path),
                    Err(err) => notify_error(format!("The page was not saved: {err}")),
                }
            }
        });
    }

    pub(super) fn toggle_reader(&self) {
        let (id, url) = match self.strip.borrow().active_tab() {
            Some(tab) => (tab.id, tab.url.clone()),
            None => return,
        };
        if url.starts_with("prism://reader/") {
            return self.command("back");
        }
        let Some(view) = self.active_view() else { return };
        view.eval_isolated("globalThis.__prism ? globalThis.__prism.article() : null".into(), move |found| {
            on_ui_thread(move |app| match found.filter(Value::is_object) {
                Some(article) => app.navigate(id, &format!("prism://reader/?id={}", remember_article(article))),
                None => app.toast("This page has no article to read."),
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn articles_are_kept_for_a_while() {
        let first = remember_article(json!({ "title": "a" }));
        assert_eq!(article(first).unwrap()["title"], "a");
        for _ in 0..ARTICLES {
            remember_article(json!({}));
        }
        assert!(article(first).is_none());
    }
}
