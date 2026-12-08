//! Lecture à l'écran (0.18.0), partie Windows : capture d'un rectangle de l'écran (GDI : les
//! fenêtres de l'application, exclues des captures, n'y sont pas ; on voit le texte de WoW
//! dessous) et reconnaissance de texte de Windows (Windows.Media.Ocr, sur le PC, sans réseau),
//! dans un fil à part.

use crate::ocr::Image;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::mpsc::{channel, Receiver, Sender};

/// Capture d'un rectangle de l'écran (pixels du bureau, origine en haut à gauche).
pub fn grab(left: i32, top: i32, w: i32, h: i32) -> Option<Image> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    if w <= 0 || h <= 0 || w > 8192 || h > 1024 {
        return None;
    }
    unsafe {
        let screen = GetDC(null_mut());
        if screen.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(screen);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let mut out = None;
        if !mem.is_null() && !bmp.is_null() && !bits.is_null() {
            let old = SelectObject(mem, bmp);
            if BitBlt(mem, 0, 0, w, h, screen, left, top, SRCCOPY) != 0 {
                GdiFlush();
                let n = (w * h * 4) as usize;
                let mut bgra = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
                for p in bgra.chunks_mut(4) {
                    p[3] = 255;
                }
                out = Some(Image { w: w as usize, h: h as usize, bgra });
            }
            SelectObject(mem, old);
        }
        if !bmp.is_null() {
            DeleteObject(bmp);
        }
        if !mem.is_null() {
            DeleteDC(mem);
        }
        ReleaseDC(null_mut(), screen);
        out
    }
}

/// Fil de reconnaissance : les lignes envoyées sont lues les plus récentes d'abord.
pub struct OcrThread {
    tx: Sender<(u64, Image)>,
    rx: Receiver<(u64, Option<String>)>,
    /// Langues des moteurs disponibles (pour le journal), une fois connues.
    pub langs: Receiver<Vec<String>>,
}

impl OcrThread {
    pub fn start() -> OcrThread {
        let (tx, jobs) = channel::<(u64, Image)>();
        let (out, rx) = channel();
        let (ltx, langs) = channel();
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
            }
            let engines = engines();
            let _ = ltx.send(engines.iter().map(|(t, _)| t.clone()).collect());
            let mut stack: Vec<(u64, Image)> = Vec::new();
            loop {
                if stack.is_empty() {
                    match jobs.recv() {
                        Ok(j) => stack.push(j),
                        Err(_) => return,
                    }
                }
                stack.extend(jobs.try_iter());
                // Au plus 32 en attente : les plus anciennes ne seraient plus à l'écran.
                if stack.len() > 32 {
                    let drop_n = stack.len() - 32;
                    for (sig, _) in stack.drain(..drop_n) {
                        let _ = out.send((sig, None));
                    }
                }
                let Some((sig, img)) = stack.pop() else { continue };
                let readings: Vec<String> = engines.iter().filter_map(|(_, e)| recognize(e, &img)).collect();
                if out.send((sig, crate::ocr::best_reading(&readings))).is_err() {
                    return;
                }
            }
        });
        OcrThread { tx, rx, langs }
    }

    pub fn submit(&self, sig: u64, img: Image) {
        let _ = self.tx.send((sig, img));
    }

    pub fn results(&self) -> Vec<(u64, Option<String>)> {
        self.rx.try_iter().collect()
    }
}

/// Moteurs de reconnaissance : celui des langues de Windows, puis le cyrillique et le grec (et
/// l'anglais) s'ils sont installés et pas déjà couverts.
fn engines() -> Vec<(String, windows::Media::Ocr::OcrEngine)> {
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Media::Ocr::OcrEngine;
    let mut out: Vec<(String, OcrEngine)> = Vec::new();
    if let Ok(e) = OcrEngine::TryCreateFromUserProfileLanguages() {
        let tag = e.RecognizerLanguage().and_then(|l| l.LanguageTag()).map(|h| h.to_string()).unwrap_or_default();
        out.push((tag, e));
    }
    for tag in ["ru", "el", "en"] {
        if out.iter().any(|(t, _)| t.to_lowercase().starts_with(tag)) {
            continue;
        }
        let Ok(lang) = Language::CreateLanguage(&HSTRING::from(tag)) else { continue };
        if OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
            if let Ok(e) = OcrEngine::TryCreateFromLanguage(&lang) {
                out.push((tag.to_string(), e));
            }
        }
    }
    out
}

fn recognize(e: &windows::Media::Ocr::OcrEngine, img: &Image) -> Option<String> {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Storage::Streams::DataWriter;
    // Lettres de WoW (14 à 20 pixels) agrandies : la reconnaissance lit mieux de grandes lettres.
    let k = if img.h < 24 { 3 } else if img.h < 40 { 2 } else { 1 };
    let big = img.upscale(k);
    let w = DataWriter::new().ok()?;
    w.WriteBytes(&big.bgra).ok()?;
    let buf = w.DetachBuffer().ok()?;
    let bmp = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(&buf, BitmapPixelFormat::Bgra8, big.w as i32, big.h as i32, BitmapAlphaMode::Ignore).ok()?;
    let r = e.RecognizeAsync(&bmp).ok()?.join().ok()?;
    let t = r.Text().ok()?.to_string();
    (!t.trim().is_empty()).then_some(t)
}
