//! EXIF / GPS metadata provider for the information panel.
//!
//! - `read_exif_metadata(path)` reads camera, exposure, focal length, GPS and
//!   taken-at fields from image EXIF.
//! - `exif_orientation(path)` reads the EXIF orientation tag from the header.
//! - `cached_exif(path)` reads from an in-memory cache and schedules a background
//!   worker thread on cache miss, so reading EXIF never blocks the UI thread.
//! - Fields left as `None` are simply hidden in the UI; partial implementation is fine.
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::SystemTime;

use exif::{In, Rational, Reader, Tag, Value};

#[derive(Clone, Debug, Default)]
pub struct ExifInfo {
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub exposure: Option<String>,
    pub aperture: Option<String>,
    pub focal_length: Option<String>,
    pub iso: Option<String>,
    pub taken_at: Option<String>,
    pub location: Option<String>,
}

impl ExifInfo {
    pub fn is_empty(&self) -> bool {
        self.camera.is_none()
            && self.lens.is_none()
            && self.exposure.is_none()
            && self.aperture.is_none()
            && self.focal_length.is_none()
            && self.iso.is_none()
            && self.taken_at.is_none()
            && self.location.is_none()
    }

    /// Rows for the right-side camera card.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(v) = &self.taken_at {
            out.push(("拍摄", v.clone()));
        }
        if let Some(v) = &self.camera {
            out.push(("相机", v.clone()));
        }
        if let Some(v) = &self.lens {
            out.push(("镜头", v.clone()));
        }
        let mut exp = String::new();
        if let Some(e) = &self.exposure {
            exp.push_str(e);
        }
        if let Some(a) = &self.aperture {
            if !exp.is_empty() {
                exp.push_str("  ");
            }
            exp.push_str(a);
        }
        if !exp.is_empty() {
            out.push(("曝光", exp));
        }
        if let Some(f) = &self.focal_length {
            out.push(("焦距", f.clone()));
        }
        if let Some(i) = &self.iso {
            out.push(("感光度", i.clone()));
        }
        out
    }
}

struct ExifWorker {
    job_tx: mpsc::Sender<PathBuf>,
    res_rx: mpsc::Receiver<(String, Option<ExifInfo>)>,
    cache: HashMap<String, Option<ExifInfo>>,
    inflight: HashSet<String>,
}

fn worker() -> &'static Mutex<ExifWorker> {
    static W: OnceLock<Mutex<ExifWorker>> = OnceLock::new();
    W.get_or_init(|| {
        let (job_tx, job_rx) = mpsc::channel::<PathBuf>();
        let (res_tx, res_rx) = mpsc::channel::<(String, Option<ExifInfo>)>();
        std::thread::Builder::new()
            .name("kk-exif-reader".into())
            .spawn(move || {
                while let Ok(path) = job_rx.recv() {
                    let info = read_exif_metadata(&path);
                    let key = cache_key(&path);
                    if res_tx.send((key, info)).is_err() {
                        break;
                    }
                    if let Some(ctx) = REPAINT_CTX.get() {
                        ctx.request_repaint();
                    }
                }
            })
            .ok();
        Mutex::new(ExifWorker {
            job_tx,
            res_rx,
            cache: HashMap::new(),
            inflight: HashSet::new(),
        })
    })
}

static REPAINT_CTX: OnceLock<eframe::egui::Context> = OnceLock::new();

pub fn set_repaint_context(ctx: eframe::egui::Context) {
    let _ = REPAINT_CTX.set(ctx);
}

pub fn invalidate_path(path: &Path) {
    let lower = path.to_string_lossy().to_lowercase();
    if let Ok(mut w) = worker().lock() {
        let stale: Vec<String> = w
            .cache
            .keys()
            .chain(w.inflight.iter())
            .filter(|k| k.to_lowercase().starts_with(&lower))
            .cloned()
            .collect::<HashSet<String>>()
            .into_iter()
            .collect();
        for k in stale {
            w.cache.remove(&k);
            w.inflight.remove(&k);
        }
    }
}

fn cache_key(path: &Path) -> String {
    let mtime = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{}|{}", path.to_string_lossy(), mtime)
}

/// Non-blocking cached lookup. On cache miss, queues a background EXIF read.
pub fn cached_exif(path: &Path) -> Option<ExifInfo> {
    let key = cache_key(path);
    let mut w = worker().lock().ok()?;
    while let Ok((k, info)) = w.res_rx.try_recv() {
        w.cache.insert(k.clone(), info);
        w.inflight.remove(&k);
    }
    if let Some(v) = w.cache.get(&key) {
        return v.clone();
    }
    if w.inflight.insert(key) {
        let _ = w.job_tx.send(path.to_path_buf());
    }
    None
}

pub fn read_exif_metadata(path: &Path) -> Option<ExifInfo> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let exif = Reader::new().read_from_container(&mut reader).ok()?;

    let camera = join_camera(ascii_field(&exif, Tag::Make), ascii_field(&exif, Tag::Model));
    let lens = ascii_field(&exif, Tag::LensModel).or_else(|| ascii_field(&exif, Tag::LensMake));
    let exposure = first_rational(&exif, Tag::ExposureTime)
        .and_then(rational_to_f64)
        .and_then(format_exposure);
    let aperture = first_rational(&exif, Tag::FNumber)
        .and_then(rational_to_f64)
        .and_then(format_aperture);
    let focal_length = first_rational(&exif, Tag::FocalLength)
        .and_then(rational_to_f64)
        .and_then(format_focal_length);
    let iso = field(&exif, Tag::PhotographicSensitivity)
        .and_then(|f| f.value.get_uint(0))
        .filter(|v| *v > 0)
        .map(|v| format!("ISO {v}"));
    let taken_at = [Tag::DateTimeOriginal, Tag::DateTimeDigitized, Tag::DateTime]
        .into_iter()
        .find_map(|tag| ascii_field(&exif, tag))
        .map(|s| format_taken_at(&s));

    let lat_vals = rationals_field(&exif, Tag::GPSLatitude);
    let lon_vals = rationals_field(&exif, Tag::GPSLongitude);
    let location = match (lat_vals, lon_vals) {
        (Some(lat), Some(lon)) => {
            let lat_ref = ascii_field(&exif, Tag::GPSLatitudeRef);
            let lon_ref = ascii_field(&exif, Tag::GPSLongitudeRef);
            format_gps_location(&lat, lat_ref.as_deref(), &lon, lon_ref.as_deref())
        }
        _ => None,
    };

    let info = ExifInfo {
        camera,
        lens,
        exposure,
        aperture,
        focal_length,
        iso,
        taken_at,
        location,
    };
    if info.is_empty() { None } else { Some(info) }
}

/// Reads only the header EXIF orientation tag; returns 1 when missing or unreadable.
pub fn exif_orientation(path: &Path) -> u16 {
    let Ok(file) = File::open(path) else {
        return 1;
    };
    let mut reader = BufReader::new(file);
    let Ok(exif) = Reader::new().read_from_container(&mut reader) else {
        return 1;
    };
    field(&exif, Tag::Orientation)
        .and_then(|f| f.value.get_uint(0))
        .filter(|v| (1..=8).contains(v))
        .map(|v| v as u16)
        .unwrap_or(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrientationTransform {
    None,
    Rotate90,
    Rotate180,
    Rotate270,
    FlipHorizontal,
    FlipVertical,
    Transpose,
    Transverse,
}

pub fn orientation_transform(orientation: u16) -> OrientationTransform {
    match orientation {
        2 => OrientationTransform::FlipHorizontal,
        3 => OrientationTransform::Rotate180,
        4 => OrientationTransform::FlipVertical,
        5 => OrientationTransform::Transpose,
        6 => OrientationTransform::Rotate90,
        7 => OrientationTransform::Transverse,
        8 => OrientationTransform::Rotate270,
        _ => OrientationTransform::None,
    }
}

fn field<'a>(exif: &'a exif::Exif, tag: Tag) -> Option<&'a exif::Field> {
    exif.get_field(tag, In::PRIMARY)
        .or_else(|| exif.fields().find(|f| f.tag == tag))
}

fn ascii_field(exif: &exif::Exif, tag: Tag) -> Option<String> {
    match &field(exif, tag)?.value {
        Value::Ascii(values) => values
            .iter()
            .map(|v| String::from_utf8_lossy(v).trim_matches('\0').trim().to_string())
            .find(|s| !s.is_empty()),
        _ => None,
    }
}

fn rationals_field(exif: &exif::Exif, tag: Tag) -> Option<Vec<Rational>> {
    match &field(exif, tag)?.value {
        Value::Rational(v) if !v.is_empty() => Some(v.clone()),
        _ => None,
    }
}

fn first_rational(exif: &exif::Exif, tag: Tag) -> Option<Rational> {
    rationals_field(exif, tag)?.into_iter().next()
}

fn rational_to_f64(r: Rational) -> Option<f64> {
    if r.denom == 0 {
        None
    } else {
        Some(r.num as f64 / r.denom as f64)
    }
}

fn trim_float(v: f64, precision: usize) -> String {
    let s = format!("{v:.precision$}");
    if s.contains('.') {
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        trimmed.to_string()
    } else {
        s
    }
}

fn join_camera(make: Option<String>, model: Option<String>) -> Option<String> {
    match (make, model) {
        (Some(make), Some(model)) => {
            let make_lower = make.to_lowercase();
            let model_lower = model.to_lowercase();
            let first_word = make_lower.split_whitespace().next().unwrap_or("");
            if model_lower.starts_with(&make_lower)
                || (!first_word.is_empty() && model_lower.starts_with(first_word))
            {
                Some(model)
            } else {
                Some(format!("{make} {model}"))
            }
        }
        (Some(make), None) => Some(make),
        (None, Some(model)) => Some(model),
        (None, None) => None,
    }
}

fn format_exposure(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    if secs < 1.0 {
        let denom = (1.0 / secs).round().max(1.0) as u64;
        Some(format!("1/{denom} s"))
    } else {
        Some(format!("{} s", trim_float(secs, 1)))
    }
}

fn format_aperture(f: f64) -> Option<String> {
    if !f.is_finite() || f <= 0.0 {
        return None;
    }
    Some(format!("f/{}", trim_float(f, 2)))
}

fn format_focal_length(mm: f64) -> Option<String> {
    if !mm.is_finite() || mm <= 0.0 {
        return None;
    }
    Some(format!("{} mm", trim_float(mm, 1)))
}

fn format_taken_at(s: &str) -> String {
    let bytes = s.as_bytes();
    if bytes.len() >= 10
        && bytes[..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b':'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b':'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
    {
        let mut out = s.to_string();
        out.replace_range(4..5, "-");
        out.replace_range(7..8, "-");
        out
    } else {
        s.to_string()
    }
}

fn format_gps_location(
    lat: &[Rational],
    lat_ref: Option<&str>,
    lon: &[Rational],
    lon_ref: Option<&str>,
) -> Option<String> {
    let lat_dir = match lat_ref.map(|s| s.trim().to_ascii_uppercase()).as_deref() {
        None | Some("N") => 'N',
        Some("S") => 'S',
        _ => return None,
    };
    let lon_dir = match lon_ref.map(|s| s.trim().to_ascii_uppercase()).as_deref() {
        None | Some("E") => 'E',
        Some("W") => 'W',
        _ => return None,
    };
    let dms = |v: &[Rational]| -> Option<f64> {
        if v.len() < 3 {
            return None;
        }
        let d = rational_to_f64(v[0])?;
        let m = rational_to_f64(v[1])?;
        let s = rational_to_f64(v[2])?;
        if d < 0.0 || !(0.0..60.0).contains(&m) || !(0.0..60.0).contains(&s) {
            return None;
        }
        Some(d + m / 60.0 + s / 3600.0)
    };
    let lat_dec = dms(lat)?;
    let lon_dec = dms(lon)?;
    if lat_dec > 90.0 || lon_dec > 180.0 {
        return None;
    }
    Some(format!(
        "{:.4}° {lat_dir}, {:.4}° {lon_dir}",
        lat_dec, lon_dec
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_transform_maps_known_and_invalid_values() {
        assert_eq!(orientation_transform(1), OrientationTransform::None);
        assert_eq!(orientation_transform(3), OrientationTransform::Rotate180);
        assert_eq!(orientation_transform(6), OrientationTransform::Rotate90);
        assert_eq!(orientation_transform(8), OrientationTransform::Rotate270);
        assert_eq!(orientation_transform(0), OrientationTransform::None);
        assert_eq!(orientation_transform(99), OrientationTransform::None);
        assert_eq!(orientation_transform(u16::MAX), OrientationTransform::None);
        assert_eq!(orientation_transform(2), OrientationTransform::FlipHorizontal);
        assert_eq!(orientation_transform(4), OrientationTransform::FlipVertical);
    }

    #[test]
    fn exif_orientation_missing_file_defaults_to_one() {
        assert_eq!(exif_orientation(Path::new("definitely_missing_file_12345.jpg")), 1);
    }

    #[test]
    fn read_exif_metadata_non_image_returns_none() {
        let dir = std::env::temp_dir().join(format!("kk_exif_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("not_exif.psd");
        std::fs::write(&file, b"8BPS\x00\x01\x00\x00\x00\x00").unwrap();
        assert!(read_exif_metadata(&file).is_none());
        assert_eq!(exif_orientation(&file), 1);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn camera_name_dedup_and_formatters() {
        assert_eq!(
            join_camera(Some("Canon".into()), Some("Canon EOS R5".into())),
            Some("Canon EOS R5".to_string())
        );
        assert_eq!(
            join_camera(Some("NIKON CORPORATION".into()), Some("NIKON Z 6".into())),
            Some("NIKON Z 6".to_string())
        );
        assert_eq!(
            join_camera(Some("SONY".into()), Some("ILCE-7M4".into())),
            Some("SONY ILCE-7M4".to_string())
        );
        assert_eq!(format_exposure(1.0 / 250.0).as_deref(), Some("1/250 s"));
        assert_eq!(format_exposure(2.0).as_deref(), Some("2 s"));
        assert_eq!(format_exposure(1.3).as_deref(), Some("1.3 s"));
        assert!(format_exposure(0.0).is_none());
        assert_eq!(format_aperture(2.8).as_deref(), Some("f/2.8"));
        assert_eq!(format_aperture(8.0).as_deref(), Some("f/8"));
        assert_eq!(format_focal_length(50.0).as_deref(), Some("50 mm"));
        assert_eq!(
            format_taken_at("2024:05:01 12:30:00"),
            "2024-05-01 12:30:00"
        );
    }

    #[test]
    fn gps_dms_to_decimal() {
        let r = |num, denom| Rational { num, denom };
        let lat = [r(31, 1), r(13, 1), r(49, 1)];
        let lon = [r(121, 1), r(28, 1), r(29, 1)];
        assert_eq!(
            format_gps_location(&lat, Some("N"), &lon, Some("E")).as_deref(),
            Some("31.2303° N, 121.4747° E")
        );
        assert!(format_gps_location(&lat, Some("X"), &lon, Some("E")).is_none());
        assert!(format_gps_location(&lat[..2], Some("N"), &lon, Some("E")).is_none());
    }
}
