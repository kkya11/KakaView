use super::*;
use std::io::Cursor;
use windows::Win32::Graphics::Gdi::{BITMAP, GetObjectW};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, STGM_READ};
use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SHCreateMemStream};

static COM_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_com_tests() -> std::sync::MutexGuard<'static, ()> {
    COM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn init_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

fn make_thumb() -> IThumbnailProvider {
    unsafe {
        let mut cf_raw: *mut std::ffi::c_void = std::ptr::null_mut();
        let hr = DllGetClassObject(&CLSID_KAKAVIEW_THUMB, &IClassFactory::IID, &mut cf_raw);
        assert!(hr.is_ok(), "DllGetClassObject failed: {hr:?}");
        let cf: IClassFactory = IClassFactory::from_raw(cf_raw);
        cf.CreateInstance(None).unwrap()
    }
}

fn check_hbitmap(hbmp: HBITMAP) -> (i32, i32) {
    assert!(!hbmp.is_invalid());
    let mut bmp = BITMAP::default();
    let copied = unsafe {
        GetObjectW(
            HGDIOBJ(hbmp.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut bmp as *mut BITMAP).cast()),
        )
    };
    assert!(copied > 0);
    assert!(bmp.bmWidth > 0 && bmp.bmHeight > 0);
    (bmp.bmWidth, bmp.bmHeight)
}

fn thumb_via_stream(bytes: &[u8], cx: u32) -> Option<(i32, i32, WTS_ALPHATYPE)> {
    let stream = unsafe { SHCreateMemStream(Some(bytes)) }.unwrap();
    let provider = make_thumb();
    let init: IInitializeWithStream = provider.cast().unwrap();
    unsafe { init.Initialize(&stream, STGM_READ.0 as u32).unwrap() };
    let mut hbmp = HBITMAP::default();
    let mut alpha = WTS_ALPHATYPE(0);
    let ok = unsafe { provider.GetThumbnail(cx, &mut hbmp, &mut alpha) }.is_ok();
    let dims = ok.then(|| {
        let d = check_hbitmap(hbmp);
        unsafe {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
        (d.0, d.1, alpha)
    });
    drop(init);
    drop(provider);
    drop(stream);
    dims
}

fn thumb_via_file(path: &std::path::Path, cx: u32) -> Option<(i32, i32)> {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let provider = make_thumb();
    let init: IInitializeWithFile = provider.cast().unwrap();
    unsafe { init.Initialize(PCWSTR(wide.as_ptr()), STGM_READ.0 as u32).unwrap() };
    let mut hbmp = HBITMAP::default();
    let mut alpha = WTS_ALPHATYPE(0);
    let ok = unsafe { provider.GetThumbnail(cx, &mut hbmp, &mut alpha) }.is_ok();
    drop(init);
    drop(provider);
    let dims = ok.then(|| {
        let d = check_hbitmap(hbmp);
        unsafe {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
        d
    });
    dims
}

fn temp_path(ext: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "kv-thumb-test-{}-{}.{ext}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ))
}

fn synthetic_psd_bytes() -> Vec<u8> {
    let thumb = RgbaImage::from_pixel(32, 16, image::Rgba([10, 180, 70, 255]));
    let mut jpeg = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(thumb)
        .write_to(&mut jpeg, image::ImageFormat::Jpeg)
        .unwrap();
    let jpeg = jpeg.into_inner();
    let mut block = Vec::new();
    block.extend_from_slice(&1u32.to_be_bytes());
    block.extend_from_slice(&32u32.to_be_bytes());
    block.extend_from_slice(&16u32.to_be_bytes());
    block.extend_from_slice(&96u32.to_be_bytes());
    block.extend_from_slice(&(32u32 * 16 * 3).to_be_bytes());
    block.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
    block.extend_from_slice(&[0, 24, 0, 1]);
    block.extend_from_slice(&jpeg);
    let block_len = block.len() as u32;
    let mut file = Vec::new();
    file.extend_from_slice(b"8BPS");
    file.extend_from_slice(&1u16.to_be_bytes());
    file.extend_from_slice(&[0; 6]);
    file.extend_from_slice(&3u16.to_be_bytes());
    file.extend_from_slice(&64u32.to_be_bytes());
    file.extend_from_slice(&128u32.to_be_bytes());
    file.extend_from_slice(&8u16.to_be_bytes());
    file.extend_from_slice(&3u16.to_be_bytes());
    file.extend_from_slice(&0u32.to_be_bytes());
    let mut res = Vec::new();
    res.extend_from_slice(b"8BIM");
    res.extend_from_slice(&1036u16.to_be_bytes());
    res.extend_from_slice(&[0, 0]);
    res.extend_from_slice(&block_len.to_be_bytes());
    res.extend_from_slice(&block);
    if res.len() % 2 == 1 {
        res.push(0);
    }
    file.extend_from_slice(&(res.len() as u32).to_be_bytes());
    file.extend_from_slice(&res);
    file.extend_from_slice(&0u32.to_be_bytes());
    file
}

fn synthetic_ai7_bytes() -> Vec<u8> {
    let mut palette = Vec::with_capacity(768);
    for i in 0..256u16 {
        palette.push((i % 256) as u8);
        palette.push(((i * 2) % 256) as u8);
        palette.push(((i * 3) % 256) as u8);
    }
    let mut stream = Vec::new();
    for _ in 0..128 {
        stream.extend_from_slice(&[0xFD, 64, 7]);
    }
    let mut raw = palette;
    raw.extend_from_slice(b"RLE");
    raw.extend_from_slice(&stream);
    let hex: String = raw.iter().map(|b| format!("{b:02X}")).collect();
    let mut file =
        b"%!PS-Adobe-3.0\n%AI7_Thumbnail: 128 64 8\n%%BeginData: 99999 Hex Bytes\n".to_vec();
    for chunk in hex.as_bytes().chunks(64) {
        file.push(b'%');
        file.extend_from_slice(chunk);
        file.extend_from_slice(b"\r\n");
    }
    file.extend_from_slice(b"%%EndData\n%%EndComments\n");
    file
}

fn synthetic_pdf_bytes() -> Vec<u8> {
    let objs = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R /Resources << >> >>\nendobj\n",
        "4 0 obj\n<< /Length 40 >>\nstream\n1 0 0 rg 0 0 200 100 re f\nendstream\nendobj\n",
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for obj in objs {
        offsets.push(pdf.len());
        pdf.extend_from_slice(obj.as_bytes());
    }
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objs.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn bad_input_and_unknown_clsid_fail_cleanly() {
    let _guard = lock_com_tests();
    init_com();
    assert_eq!(DllCanUnloadNow(), S_OK);
    let hr = DllGetClassObject(
        &GUID::from_u128(1),
        &IClassFactory::IID,
        &mut std::ptr::null_mut(),
    );
    assert_eq!(hr, CLASS_E_CLASSNOTAVAILABLE);
    let provider = make_thumb();
    let mut hbmp = HBITMAP::default();
    let mut alpha = WTS_ALPHATYPE(0);
    assert!(unsafe { provider.GetThumbnail(128, &mut hbmp, &mut alpha) }.is_err());
    drop(provider);
    assert!(thumb_via_stream(&[0xABu8; 4096], 128).is_none());
    assert_eq!(DllCanUnloadNow(), S_OK);
}

#[test]
fn synthetic_psd_ai_pdf_via_all_initializers() {
    let _guard = lock_com_tests();
    init_com();
    let psd = synthetic_psd_bytes();
    let ai = synthetic_ai7_bytes();
    let pdf = synthetic_pdf_bytes();

    for (name, bytes, ext) in [("psd", &psd, "psd"), ("ai", &ai, "ai"), ("pdf", &pdf, "pdf")] {
        let (w, h, _) = thumb_via_stream(bytes, 128)
            .unwrap_or_else(|| panic!("{name} stream thumb failed"));
        assert!(w.max(h) <= 128);
        let path = temp_path(ext);
        std::fs::write(&path, bytes).unwrap();
        let dims =
            thumb_via_file(&path, 128).unwrap_or_else(|| panic!("{name} file thumb failed"));
        assert_eq!(dims.1, h, "{name} file height mismatches stream");
        assert!(dims.0 > 0);

        let provider = make_thumb();
        let wide: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let item: IShellItem =
                SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).unwrap();
            let init: IInitializeWithItem = provider.cast().unwrap();
            init.Initialize(&item, STGM_READ.0 as u32).unwrap();
            let mut hbmp = HBITMAP::default();
            let mut alpha = WTS_ALPHATYPE(0);
            provider.GetThumbnail(128, &mut hbmp, &mut alpha).unwrap();
            let _ = check_hbitmap(hbmp);
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
        let _ = std::fs::remove_file(&path);
    }
    assert_eq!(DllCanUnloadNow(), S_OK);
}

#[test]
fn real_samples_if_configured() {
    let Ok(dir) = std::env::var("KAKAVIEW_THUMB_TEST_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    if !dir.is_dir() {
        return;
    }
    let _guard = lock_com_tests();
    init_com();
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(ext.as_str(), "psd" | "psb" | "ai" | "pdf") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let Some((w, h, _)) = thumb_via_stream(&bytes, 256) else {
            continue;
        };
        assert!(w.max(h) <= 256);
        let (fw, fh) = thumb_via_file(&path, 256).expect("file init failed");
        assert!((fw - w).abs() <= 2 && (fh - h).abs() <= 2);
        checked += 1;
    }
    assert!(
        checked > 0,
        "KAKAVIEW_THUMB_TEST_DIR contained no decodable samples"
    );
    assert_eq!(DllCanUnloadNow(), S_OK);
}

#[test]
fn badge_text_mapping_by_extension() {
    assert_eq!(badge::badge_text_for_ext("psd"), Some("PSD"));
    assert_eq!(badge::badge_text_for_ext("PSD"), Some("PSD"));
    assert_eq!(badge::badge_text_for_ext("psb"), Some("PSB"));
    assert_eq!(badge::badge_text_for_ext("PSB"), Some("PSB"));
    assert_eq!(badge::badge_text_for_ext("ai"), Some("AI"));
    assert_eq!(badge::badge_text_for_ext("pdf"), Some("PDF"));
    assert_eq!(badge::badge_text_for_ext("eps"), Some("EPS"));
    assert_eq!(badge::badge_text_for_ext("svg"), Some("SVG"));
    assert_eq!(badge::badge_text_for_ext("tif"), Some("TIFF"));
    assert_eq!(badge::badge_text_for_ext("tiff"), Some("TIFF"));
    assert_eq!(badge::badge_text_for_ext("png"), None);
    assert_eq!(badge::badge_text_for_ext("jpg"), None);
    assert_eq!(badge::badge_text_for_ext("jpeg"), None);
    assert_eq!(badge::badge_text_for_ext(""), None);

    assert_eq!(badge::badge_text_for_path(PathBuf::from("a/b/PSB.PSB").as_path()), Some("PSB"));
    assert_eq!(badge::badge_text_for_path(PathBuf::from("a/b/pic.psd").as_path()), Some("PSD"));
    assert_eq!(badge::badge_text_for_path(PathBuf::from("a/b/pic.png").as_path()), None);
}

#[test]
fn badge_composite_pixel_behavior() {
    for edge in [32u32, 64, 256] {
        for label in ["PSD", "PSB", "AI", "PDF", "EPS", "SVG", "TIFF"] {
            let mut img = RgbaImage::from_pixel(edge, edge, image::Rgba([240, 220, 180, 255]));
            badge::apply_badge(&mut img, label);
            let corner = img.get_pixel(0, 0).0;
            assert_eq!(corner, [240, 220, 180, 255], "{label}@{edge} corner changed");
            let top = img.get_pixel(edge / 2, edge / 8).0;
            assert_eq!(top, [240, 220, 180, 255], "{label}@{edge} top area changed");

            let mut changed = 0usize;
            let mut max_lum = 0u32;
            for y in edge / 2..edge {
                for x in 0..edge / 2 {
                    let p = img.get_pixel(x, y).0;
                    assert_eq!(p[3], 255, "{label}@{edge} alpha changed");
                    if p != [240, 220, 180, 255] {
                        changed += 1;
                    }
                    let lum = u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]);
                    max_lum = max_lum.max(lum);
                }
            }
            assert!(changed > 20, "{label}@{edge} badge region barely changed: {changed}");
            assert!(max_lum > 720, "{label}@{edge} white text missing: max_lum={max_lum}");
        }
    }

    let mut tiny = RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 40]));
    badge::apply_badge(&mut tiny, "PSD");
    assert_eq!(tiny.get_pixel(0, 0).0, [10, 20, 30, 40]);

    let mut transparent = RgbaImage::from_pixel(64, 64, image::Rgba([200, 100, 50, 0]));
    badge::apply_badge(&mut transparent, "PDF");
    let p = transparent.get_pixel(4, 60).0;
    assert!(p[3] > 180, "badge should be opaque over transparent bg: {p:?}");
    assert_eq!(transparent.get_pixel(0, 0).0, [200, 100, 50, 0]);
}

fn read_hbitmap_pixels(hbmp: HBITMAP, w: i32, h: i32) -> Vec<[u8; 4]> {
    unsafe {
        let dst_dc = windows::Win32::Graphics::Gdi::CreateCompatibleDC(None);
        let src_dc = windows::Win32::Graphics::Gdi::CreateCompatibleDC(None);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits = std::ptr::null_mut();
        let dib = windows::Win32::Graphics::Gdi::CreateDIBSection(
            None,
            &mut bmi,
            windows::Win32::Graphics::Gdi::DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .unwrap();
        let old_dst = windows::Win32::Graphics::Gdi::SelectObject(dst_dc, HGDIOBJ(dib.0));
        let old_src = windows::Win32::Graphics::Gdi::SelectObject(src_dc, HGDIOBJ(hbmp.0));
        assert!(windows::Win32::Graphics::Gdi::BitBlt(
            dst_dc, 0, 0, w, h, Some(src_dc), 0, 0, windows::Win32::Graphics::Gdi::SRCCOPY
        )
        .is_ok());
        let raw = std::slice::from_raw_parts(bits.cast::<u8>(), (w * h * 4) as usize);
        let out: Vec<[u8; 4]> = raw.chunks_exact(4).map(|c| [c[2], c[1], c[0], c[3]]).collect();
        windows::Win32::Graphics::Gdi::SelectObject(src_dc, old_src);
        windows::Win32::Graphics::Gdi::SelectObject(dst_dc, old_dst);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = windows::Win32::Graphics::Gdi::DeleteDC(src_dc);
        let _ = windows::Win32::Graphics::Gdi::DeleteDC(dst_dc);
        out
    }
}

fn file_thumb_hbitmap(path: &std::path::Path, cx: u32) -> (Vec<[u8; 4]>, i32, i32) {
    let provider = make_thumb();
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let init: IInitializeWithFile = provider.cast().unwrap();
    unsafe { init.Initialize(PCWSTR(wide.as_ptr()), STGM_READ.0 as u32).unwrap() };
    let mut hbmp = HBITMAP::default();
    let mut alpha = WTS_ALPHATYPE(0);
    unsafe { provider.GetThumbnail(cx, &mut hbmp, &mut alpha).unwrap() };
    let (bw, bh) = check_hbitmap(hbmp);
    let pixels = read_hbitmap_pixels(hbmp, bw, bh);
    unsafe { let _ = DeleteObject(HGDIOBJ(hbmp.0)); }
    drop(init);
    drop(provider);
    (pixels, bw, bh)
}

#[test]
fn file_thumbnails_carry_badges_distinguishing_psd_psb_and_ai_pdf() {
    let _guard = lock_com_tests();
    init_com();

    let psd_bytes = synthetic_psd_bytes();
    let mut psb_bytes = psd_bytes.clone();
    psb_bytes[4] = 0;
    psb_bytes[5] = 2;

    let p_psd = temp_path("psd");
    let p_psb = temp_path("psb");
    std::fs::write(&p_psd, &psd_bytes).unwrap();
    std::fs::write(&p_psb, &psb_bytes).unwrap();
    let (px_psd, w1, h1) = file_thumb_hbitmap(&p_psd, 128);
    let (px_psb, w2, h2) = file_thumb_hbitmap(&p_psb, 128);
    assert_eq!((w1, h1), (w2, h2));
    assert_ne!(px_psd, px_psb, "PSD and PSB badges must differ");
    assert!(px_psd.iter().any(|c| c[0] > 245 && c[1] > 245 && c[2] > 245), "PSD white text missing");
    assert!(px_psb.iter().any(|c| c[0] > 245 && c[1] > 245 && c[2] > 245), "PSB white text missing");
    let _ = std::fs::remove_file(&p_psd);
    let _ = std::fs::remove_file(&p_psb);

    let mut ai_px = Vec::new();
    let mut pdf_px = Vec::new();
    for (ext, bytes, out) in [
        ("ai", synthetic_ai7_bytes(), &mut ai_px),
        ("pdf", synthetic_pdf_bytes(), &mut pdf_px),
    ] {
        let p = temp_path(ext);
        std::fs::write(&p, &bytes).unwrap();
        let (px, _, _) = file_thumb_hbitmap(&p, 128);
        assert!(px.iter().any(|c| c[0] > 245 && c[1] > 245 && c[2] > 245), "{ext} white text missing");
        *out = px;
        let _ = std::fs::remove_file(&p);
    }
    assert_ne!(ai_px, pdf_px);
}

#[test]
fn registered_clsid_instantiates_via_registry() {

    let _guard = lock_com_tests();
    init_com();
    // Requires HKCU registration (kakaview.exe --register-default); skip in clean CI.
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    let Ok(provider) = (unsafe {
        CoCreateInstance::<Option<&IUnknown>, IThumbnailProvider>(
            &CLSID_KAKAVIEW_THUMB,
            None,
            CLSCTX_INPROC_SERVER,
        )
    }) else {
        return;
    };
    let path = std::env::temp_dir().join(format!("kv-thumb-reg-{}.psd", std::process::id()));
    std::fs::write(&path, synthetic_psd_bytes()).unwrap();
    let wide: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let init: IInitializeWithFile = provider.cast().unwrap();
    unsafe { init.Initialize(PCWSTR(wide.as_ptr()), STGM_READ.0 as u32).unwrap() };
    let mut hbmp = HBITMAP::default();
    let mut alpha = WTS_ALPHATYPE(0);
    unsafe { provider.GetThumbnail(128, &mut hbmp, &mut alpha).unwrap() };
    let _ = check_hbitmap(hbmp);
    unsafe { let _ = DeleteObject(HGDIOBJ(hbmp.0)); }
    let _ = std::fs::remove_file(&path);
}



fn stream_thumb_hbitmap(stream_bytes: &[u8], cx: u32) -> (Vec<[u8; 4]>, i32, i32) {
    let stream = unsafe { SHCreateMemStream(Some(stream_bytes)) }.unwrap();
    let provider = make_thumb();
    let init: IInitializeWithStream = provider.cast().unwrap();
    unsafe { init.Initialize(&stream, STGM_READ.0 as u32).unwrap() };
    let mut hbmp = HBITMAP::default();
    let mut alpha = WTS_ALPHATYPE(0);
    unsafe { provider.GetThumbnail(cx, &mut hbmp, &mut alpha).unwrap() };
    let (bw, bh) = check_hbitmap(hbmp);
    let pixels = read_hbitmap_pixels(hbmp, bw, bh);
    unsafe { let _ = DeleteObject(HGDIOBJ(hbmp.0)); }
    drop(init);
    drop(provider);
    drop(stream);
    (pixels, bw, bh)
}

#[test]
fn explorer_style_memory_streams_carry_accurate_badges() {
    let _guard = lock_com_tests();
    init_com();

    let psd_bytes = synthetic_psd_bytes();
    let mut psb_bytes = psd_bytes.clone();
    psb_bytes[4] = 0;
    psb_bytes[5] = 2;

    let (px_psd, w1, h1) = stream_thumb_hbitmap(&psd_bytes, 128);
    let (px_psb, w2, h2) = stream_thumb_hbitmap(&psb_bytes, 128);
    assert_eq!((w1, h1), (w2, h2));
    assert_ne!(px_psd, px_psb, "Anonymous stream PSD vs PSB must have different badges");
    assert!(px_psd.iter().any(|c| c[0] > 245 && c[1] > 245 && c[2] > 245));

    let pdf_bytes = synthetic_pdf_bytes();
    let mut ai_pdf_bytes = pdf_bytes.clone();
    ai_pdf_bytes.extend_from_slice(b"\n% XMP meta http://ns.adobe.com/illustrator/1.0/\n");
    let (px_pdf, _, _) = stream_thumb_hbitmap(&pdf_bytes, 128);
    let (px_ai_pdf, _, _) = stream_thumb_hbitmap(&ai_pdf_bytes, 128);
    assert_ne!(px_pdf, px_ai_pdf, "Anonymous PDF vs PDF-compatible AI must have different badges");

    let (px_ai7, _, _) = stream_thumb_hbitmap(&synthetic_ai7_bytes(), 128);
    assert!(px_ai7.iter().any(|c| c[0] > 245 && c[1] > 245 && c[2] > 245));

    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"32\"><rect width=\"64\" height=\"32\" fill=\"#cc4422\"/></svg>";
    let (px_svg, _, _) = stream_thumb_hbitmap(svg_bytes, 128);
    assert!(px_svg.iter().any(|c| c[0] > 245 && c[1] > 245 && c[2] > 245));


}
