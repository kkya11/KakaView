use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use image::RgbaImage;
use pdfium_render::prelude::*;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW};

use crate::input::{Reader, Source};

const MAX_EDGE: u32 = 1024;
const MAX_SCALE: f32 = 4.0;
const MAX_PDF_BYTES: u64 = 2 * 1024 * 1024 * 1024;

static PDFIUM: OnceLock<Result<Pdfium, String>> = OnceLock::new();
static PDFIUM_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn page1_thumbnail(source: &Source, cx: u32) -> Result<RgbaImage, String> {
    let reader = source.open_reader().ok_or("无法读取文件")?;
    if reader.len() > MAX_PDF_BYTES {
        return Err("PDF 文件过大".into());
    }
    let mutex = PDFIUM_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    let pdfium = pdfium_instance()?;
    let length = reader.len();
    let doc = pdfium
        .load_pdf_from_reader(InputAdapter { reader, pos: 0 }, None)
        .map_err(|e| format!("PDF 打开失败：{e}"))?;
    let pages = doc.pages();
    if length == 0 || pages.len() == 0 {
        return Err("PDF 没有页面".into());
    }
    let page = pages
        .get(0)
        .map_err(|e| format!("读取首页失败：{e}"))?;
    let pw = page.width().value.max(1.0);
    let ph = page.height().value.max(1.0);
    let target = cx.clamp(32, MAX_EDGE) as f32;
    let scale = (target / pw.max(ph)).min(MAX_SCALE);
    let config = PdfRenderConfig::new()
        .scale_page_by_factor(scale)
        .render_annotations(true);
    let bitmap = page
        .render_with_config(&config)
        .map_err(|e| format!("PDF 首页渲染失败：{e}"))?;
    let image = bitmap.as_image().into_rgba8();
    Ok(fit_thumbnail(&image, target.round() as u32))
}

fn fit_thumbnail(img: &RgbaImage, max_edge: u32) -> RgbaImage {
    if img.width().max(img.height()) <= max_edge {
        return img.clone();
    }
    let longest = u64::from(img.width().max(img.height()));
    let fit = |dim: u32| (u64::from(dim) * u64::from(max_edge) / longest).max(1) as u32;
    image::imageops::thumbnail(img, fit(img.width()), fit(img.height()))
}

struct InputAdapter {
    reader: Reader,
    pos: u64,
}

impl Read for InputAdapter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let avail = self.reader.len().saturating_sub(self.pos);
        let take = (buf.len() as u64).min(avail) as usize;
        if take == 0 {
            return Ok(0);
        }
        if !self.reader.read_at(self.pos, &mut buf[..take]) {
            return Err(std::io::Error::other("PDF 读取失败"));
        }
        self.pos += take as u64;
        Ok(take)
    }
}

impl Seek for InputAdapter {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let len = self.reader.len() as i128;
        let next = match from {
            SeekFrom::Start(v) => v as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => len + d as i128,
        };
        if next < 0 || next > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek out of range",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

fn pdfium_instance() -> Result<&'static Pdfium, String> {
    let res = PDFIUM.get_or_init(|| {
        for path in candidate_pdfium_paths() {
            if path.is_file()
                && let Ok(bindings) = Pdfium::bind_to_library(&path)
            {
                return Ok(Pdfium::new(bindings));
            }
        }
        Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name())
            .map(Pdfium::new)
            .map_err(|e| format!("找不到 pdfium.dll：{e}"))
    });
    res.as_ref().map_err(|e| e.clone())
}

fn candidate_pdfium_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = self_dll_dir() {
        out.push(dir.join("pdfium.dll"));
        out.push(dir.join("assets").join("pdfium.dll"));
    }
    #[cfg(test)]
    {
        out.push(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("assets")
                .join("pdfium.dll"),
        );
    }
    out
}

fn self_dll_dir() -> Option<PathBuf> {
    unsafe {
        let mut hmod = HMODULE::default();
        GetModuleHandleExW(
            windows::Win32::System::LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                | windows::Win32::System::LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            windows::core::PCWSTR(self_dll_dir as *const u16),
            &mut hmod,
        )
        .ok()?;
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(Some(hmod), &mut buf) as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        PathBuf::from(String::from_utf16_lossy(&buf[..n]))
            .parent()
            .map(|p| p.to_path_buf())
    }
}
