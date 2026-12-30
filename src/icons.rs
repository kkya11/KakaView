//! Unified minimalist vector icon set for KakaView.
//!
//! Design system:
//! - 24x24 grid, consistent optical size (most glyphs occupy 4..20, ~16x16 body)
//! - Stroke width is fixed per size tier (1.25px up to 16px, 1.5px up to 20px,
//!   1.75px above) instead of scaling linearly, so one glyph has the same
//!   weight everywhere; rounded joins & round caps
//! - All glyphs are rendered from the official Lucide path data in
//!   `icons_lucide.rs` (ISC licence, free for commercial use), flattened by the
//!   small SVG path parser below and stroked with epaint polylines.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui::{Color32, Mesh, Painter, Pos2, Shape, Stroke, Vec2, pos2};

#[path = "icons_lucide.rs"]
mod lucide_data;

/// Lucide glyphs live on a 24 grid with only 2 units of padding (body 2..22).
/// Scaling the paths slightly about the centre keeps the optical size compact.
const LUCIDE_SCALE: f32 = 0.87;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    ZoomIn,
    ZoomOut,
    Fit,        // 适应窗口 (取景框)
    ActualSize, // 1:1 实际大小
    RotateLeft,
    RotateRight,
    FlipH,
    FlipV,
    Fullscreen,
    FullscreenExit,
    Download,
    Image,
    Aperture,
    Info,
    Close,
    Minus,
    Maximize,
    Restore,
    Folder,
    FolderOpen,
    Grid, // 缩略图面板
    ThumbPanel,
    InfoPanel,
    Check,
    Copy,
    CopyFiles,
    External,
    Ps, // Photoshop
    Trash,
    Remove,
    Star,
    StarFilled,
    Pin,
    Search,
    Plus,
    More,
    Drop,
    Sun,
    Checker,
    Layers,
    Page,
    FileText,
    Eye,
    EyeOff,
    ArrowRight,
    Keyboard,
    Wallpaper,
    Reset,
    Moon,
    Edit,
    Settings,
    Lock,
}

#[inline]
fn stroke(width: f32, color: Color32) -> Stroke {
    Stroke::new(width, color)
}

// ───────────────────────────── SVG path parsing ─────────────────────────────

/// One flattened sub-path in Lucide's 24x24 grid coordinates.
#[derive(Clone, Debug)]
struct SubPath {
    pts: Vec<(f32, f32)>,
    closed: bool,
}

struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_sep(&mut self) {
        while let Some(&c) = self.bytes.get(self.pos) {
            if c == b',' || c == b' ' || c == b'\t' || c == b'\n' || c == b'\r' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn at_number(&mut self) -> bool {
        self.skip_sep();
        matches!(self.peek(), Some(c) if c == b'-' || c == b'+' || c == b'.' || c.is_ascii_digit())
    }

    fn number(&mut self) -> f32 {
        self.skip_sep();
        let start = self.pos;
        if matches!(self.peek(), Some(b'-') | Some(b'+')) {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            let save = self.pos;
            self.pos += 1;
            if matches!(self.peek(), Some(b'-') | Some(b'+')) {
                self.pos += 1;
            }
            if matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                    self.pos += 1;
                }
            } else {
                self.pos = save;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.0)
    }

    /// Arc flags are single `0`/`1` characters that may be glued to the next number.
    fn flag(&mut self) -> bool {
        self.skip_sep();
        let v = self.peek() == Some(b'1');
        if self.peek().is_some() {
            self.pos += 1;
        }
        v
    }
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

fn push_cubic(
    out: &mut Vec<(f32, f32)>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
) {
    let len = dist(p0, p1) + dist(p1, p2) + dist(p2, p3);
    let n = ((len * 1.6) as usize).clamp(4, 32);
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let mt = 1.0 - t;
        let a = mt * mt * mt;
        let b = 3.0 * mt * mt * t;
        let c = 3.0 * mt * t * t;
        let d = t * t * t;
        out.push((
            a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
            a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
        ));
    }
}

fn push_quad(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) {
    let len = dist(p0, p1) + dist(p1, p2);
    let n = ((len * 1.6) as usize).clamp(4, 24);
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let mt = 1.0 - t;
        let a = mt * mt;
        let b = 2.0 * mt * t;
        let c = t * t;
        out.push((
            a * p0.0 + b * p1.0 + c * p2.0,
            a * p0.1 + b * p1.1 + c * p2.1,
        ));
    }
}

/// Endpoint -> centre parameterisation, per the SVG 1.1 implementation notes.
#[allow(clippy::too_many_arguments)]
fn push_arc(
    out: &mut Vec<(f32, f32)>,
    from: (f32, f32),
    rx: f32,
    ry: f32,
    x_axis_rot_deg: f32,
    large_arc: bool,
    sweep: bool,
    to: (f32, f32),
) {
    let (x1, y1) = from;
    let (x2, y2) = to;
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx < 1e-6 || ry < 1e-6 || ((x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6) {
        out.push(to);
        return;
    }

    let phi = x_axis_rot_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();

    let dx2 = (x1 - x2) / 2.0;
    let dy2 = (y1 - y2) / 2.0;
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;

    let lam = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }

    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = sign
        * (if den > 0.0 {
            (num / den).max(0.0).sqrt()
        } else {
            0.0
        });
    let cxp = coef * rx * y1p / ry;
    let cyp = -coef * ry * x1p / rx;

    let cx = cos_phi * cxp - sin_phi * cyp + (x1 + x2) / 2.0;
    let cy = sin_phi * cxp + cos_phi * cyp + (y1 + y2) / 2.0;

    let ang = |ux: f32, uy: f32| (uy.atan2(ux) * 180.0 / std::f32::consts::PI + 360.0) % 360.0;
    let theta1 = ang((x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dtheta = ang((-x1p - cxp) / rx, (-y1p - cyp) / ry) - theta1;
    if !sweep && dtheta > 0.0 {
        dtheta -= 360.0;
    } else if sweep && dtheta < 0.0 {
        dtheta += 360.0;
    }

    let n = ((dtheta.abs() / 360.0 * 64.0).ceil() as usize).clamp(3, 96);
    for i in 1..=n {
        let t = theta1 + dtheta * (i as f32 / n as f32);
        let (st, ct) = (t.to_radians().sin(), t.to_radians().cos());
        out.push((
            cx + rx * ct * cos_phi - ry * st * sin_phi,
            cy + rx * ct * sin_phi + ry * st * cos_phi,
        ));
    }
}

/// Parse an SVG `d` attribute (M m L l H h V v C c S s Q q T t A a Z z) into flattened polylines.
fn parse_svg_path(d: &str) -> Vec<SubPath> {
    let mut sc = Scanner::new(d);
    let mut out: Vec<SubPath> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    let mut cur_cmd: u8 = 0;
    let mut last_cubic: Option<(f32, f32)> = None;
    let mut last_quad: Option<(f32, f32)> = None;

    loop {
        sc.skip_sep();
        let Some(c) = sc.peek() else { break };
        let cmd = if c.is_ascii_alphabetic() {
            sc.pos += 1;
            cur_cmd = c;
            c
        } else if sc.at_number() && cur_cmd != 0 {
            // Implicit repetition; M/m repeat as L/l.
            match cur_cmd {
                b'M' => b'L',
                b'm' => b'l',
                other => other,
            }
        } else {
            break;
        };

        match cmd {
            b'M' | b'm' => {
                if cur.len() > 1 {
                    out.push(SubPath {
                        pts: std::mem::take(&mut cur),
                        closed: false,
                    });
                } else {
                    cur.clear();
                }
                let nx = sc.number();
                let ny = sc.number();
                if cmd == b'm' {
                    x += nx;
                    y += ny;
                } else {
                    x = nx;
                    y = ny;
                }
                sx = x;
                sy = y;
                cur.push((x, y));
                last_cubic = None;
                last_quad = None;
            }
            b'L' | b'l' => {
                let nx = sc.number();
                let ny = sc.number();
                if cmd == b'l' {
                    x += nx;
                    y += ny;
                } else {
                    x = nx;
                    y = ny;
                }
                cur.push((x, y));
                last_cubic = None;
                last_quad = None;
            }
            b'H' | b'h' => {
                let v = sc.number();
                x = if cmd == b'h' { x + v } else { v };
                cur.push((x, y));
                last_cubic = None;
                last_quad = None;
            }
            b'V' | b'v' => {
                let v = sc.number();
                y = if cmd == b'v' { y + v } else { v };
                cur.push((x, y));
                last_cubic = None;
                last_quad = None;
            }
            b'C' | b'c' => {
                let (mut x1, mut y1) = (sc.number(), sc.number());
                let (mut x2, mut y2) = (sc.number(), sc.number());
                let (mut x3, mut y3) = (sc.number(), sc.number());
                if cmd == b'c' {
                    x1 += x;
                    y1 += y;
                    x2 += x;
                    y2 += y;
                    x3 += x;
                    y3 += y;
                }
                push_cubic(&mut cur, (x, y), (x1, y1), (x2, y2), (x3, y3));
                x = x3;
                y = y3;
                last_cubic = Some((x2, y2));
                last_quad = None;
            }
            b'S' | b's' => {
                let c1 = match last_cubic {
                    Some((px, py)) => (2.0 * x - px, 2.0 * y - py),
                    None => (x, y),
                };
                let (mut x2, mut y2) = (sc.number(), sc.number());
                let (mut x3, mut y3) = (sc.number(), sc.number());
                if cmd == b's' {
                    x2 += x;
                    y2 += y;
                    x3 += x;
                    y3 += y;
                }
                push_cubic(&mut cur, (x, y), c1, (x2, y2), (x3, y3));
                x = x3;
                y = y3;
                last_cubic = Some((x2, y2));
                last_quad = None;
            }
            b'Q' | b'q' => {
                let (mut x1, mut y1) = (sc.number(), sc.number());
                let (mut x2, mut y2) = (sc.number(), sc.number());
                if cmd == b'q' {
                    x1 += x;
                    y1 += y;
                    x2 += x;
                    y2 += y;
                }
                push_quad(&mut cur, (x, y), (x1, y1), (x2, y2));
                x = x2;
                y = y2;
                last_quad = Some((x1, y1));
                last_cubic = None;
            }
            b'T' | b't' => {
                let c1 = match last_quad {
                    Some((px, py)) => (2.0 * x - px, 2.0 * y - py),
                    None => (x, y),
                };
                let (mut x2, mut y2) = (sc.number(), sc.number());
                if cmd == b't' {
                    x2 += x;
                    y2 += y;
                }
                push_quad(&mut cur, (x, y), c1, (x2, y2));
                x = x2;
                y = y2;
                last_quad = Some(c1);
                last_cubic = None;
            }
            b'A' | b'a' => {
                let rx = sc.number();
                let ry = sc.number();
                let rot = sc.number();
                let large = sc.flag();
                let sweep = sc.flag();
                let (mut x2, mut y2) = (sc.number(), sc.number());
                if cmd == b'a' {
                    x2 += x;
                    y2 += y;
                }
                push_arc(&mut cur, (x, y), rx, ry, rot, large, sweep, (x2, y2));
                x = x2;
                y = y2;
                last_cubic = None;
                last_quad = None;
            }
            b'Z' | b'z' => {
                if cur.len() > 1 {
                    out.push(SubPath {
                        pts: std::mem::take(&mut cur),
                        closed: true,
                    });
                } else {
                    cur.clear();
                }
                x = sx;
                y = sy;
                last_cubic = None;
                last_quad = None;
            }
            _ => break,
        }
    }

    if cur.len() > 1 {
        out.push(SubPath {
            pts: cur,
            closed: false,
        });
    }
    out
}

/// Parsed Lucide glyphs are cached: icons are redrawn every frame.
fn lucide_subpaths(name: &'static str) -> Arc<Vec<SubPath>> {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<Vec<SubPath>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    if let Ok(guard) = cache.lock()
        && let Some(found) = guard.get(name)
    {
        return found.clone();
    }

    let parsed: Vec<SubPath> = lucide_data::lucide_paths(name)
        .map(|ds| ds.iter().flat_map(|d| parse_svg_path(d)).collect())
        .unwrap_or_default();
    let parsed = Arc::new(parsed);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(name, parsed.clone());
    }
    parsed
}

fn is_sharp(a: Vec2, b: Vec2) -> bool {
    let (la, lb) = (a.length(), b.length());
    if la < 1e-4 || lb < 1e-4 {
        return false;
    }
    (a.x * b.x + a.y * b.y) / (la * lb) < 0.92
}

// ─────────────────────────────── icon canvas ────────────────────────────────

struct IconCanvas<'a> {
    painter: &'a Painter,
    c: Pos2,
    u: f32,
    w: f32,
    col: Color32,
}

impl<'a> IconCanvas<'a> {
    #[inline]
    fn pt(&self, x: f32, y: f32) -> Pos2 {
        pos2(
            self.c.x + (x - 12.0) * self.u,
            self.c.y + (y - 12.0) * self.u,
        )
    }

    /// Lucide grid point (24x24, 2 units of padding) mapped onto the KakaView optical body.
    #[inline]
    fn lpt(&self, x: f32, y: f32) -> Pos2 {
        self.pt(
            12.0 + (x - 12.0) * LUCIDE_SCALE,
            12.0 + (y - 12.0) * LUCIDE_SCALE,
        )
    }

    // ── Lucide rendering ──

    /// Draw a Lucide glyph (outline only).
    fn lucide(&self, name: &'static str) {
        for sub in lucide_subpaths(name).iter() {
            self.stroke_sub(sub);
        }
    }

    /// Draw a Lucide glyph whose closed outline is additionally filled.
    fn lucide_filled(&self, name: &'static str, fill: Color32) {
        for sub in lucide_subpaths(name).iter() {
            if sub.closed && sub.pts.len() >= 3 {
                let pts: Vec<Pos2> = sub.pts.iter().map(|&(x, y)| self.lpt(x, y)).collect();
                let (mut sx, mut sy) = (0.0f32, 0.0f32);
                for &(x, y) in &sub.pts {
                    sx += x;
                    sy += y;
                }
                let n = sub.pts.len() as f32;
                let center = self.lpt(sx / n, sy / n);

                // Fan from the centroid: glyph outlines used here are star-shaped.
                let mut mesh = Mesh::default();
                let base = mesh.vertices.len() as u32;
                mesh.colored_vertex(center, fill);
                for p in &pts {
                    mesh.colored_vertex(*p, fill);
                }
                let count = pts.len() as u32;
                for i in 0..count {
                    mesh.add_triangle(base, base + 1 + i, base + 1 + (i + 1) % count);
                }
                self.painter.add(Shape::Mesh(Arc::new(mesh)));
            }
            self.stroke_sub(sub);
        }
    }

    fn stroke_sub(&self, sub: &SubPath) {
        if sub.pts.len() < 2 {
            return;
        }

        // Lucide renders zero-length lines (`M12 8h.01`) as round dots.
        let (mut min_x, mut max_x) = (f32::MAX, f32::MIN);
        let (mut min_y, mut max_y) = (f32::MAX, f32::MIN);
        let (mut sum_x, mut sum_y) = (0.0f32, 0.0f32);
        for &(x, y) in &sub.pts {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            sum_x += x;
            sum_y += y;
        }
        if (max_x - min_x).max(max_y - min_y) < 0.6 {
            let n = sub.pts.len() as f32;
            self.painter
                .circle_filled(self.lpt(sum_x / n, sum_y / n), self.w * 0.5, self.col);
            return;
        }

        let mut pts: Vec<Pos2> = Vec::with_capacity(sub.pts.len());
        for &(x, y) in &sub.pts {
            let p = self.lpt(x, y);
            if pts.last().is_none_or(|last| last.distance(p) > 0.01) {
                pts.push(p);
            }
        }
        if sub.closed && pts.len() > 2 && pts[0].distance(pts[pts.len() - 1]) <= 0.01 {
            pts.pop();
        }
        if pts.len() < 2 {
            return;
        }

        let st = stroke(self.w, self.col);
        if sub.closed {
            self.painter.add(Shape::closed_line(pts.clone(), st));
        } else {
            self.painter.add(Shape::line(pts.clone(), st));
        }

        // epaint strokes with mitred joins and no caps: round both here.
        let r = self.w * 0.5;
        let n = pts.len();
        for i in 0..n {
            let sharp = if sub.closed {
                is_sharp(pts[i] - pts[(i + n - 1) % n], pts[(i + 1) % n] - pts[i])
            } else if i == 0 || i == n - 1 {
                true // round cap
            } else {
                is_sharp(pts[i] - pts[i - 1], pts[i + 1] - pts[i])
            };
            if sharp {
                self.painter.circle_filled(pts[i], r, self.col);
            }
        }
    }
}

pub fn draw(painter: &Painter, icon: Icon, center: Pos2, size: f32, color: Color32) {
    // 线宽按尺寸分三档固定（theme::size::ICON_SM 16 → 1.25 / ICON_MD 20 → 1.5 /
    // ICON_LG 24 → 1.75），不再随 size 线性变化：同一图标在任何位置粗细一致，
    // 也不会在 <13.3px 时被钳到 1.0。密笔画（keyboard / pin / eye-off）在 16px 档仍有缝隙。
    let w = if size <= 16.0 {
        1.25
    } else if size <= 20.0 {
        1.5
    } else {
        1.75
    };
    draw_stroke(painter, icon, center, size, color, w)
}

pub fn draw_stroke(painter: &Painter, icon: Icon, c: Pos2, size: f32, color: Color32, w: f32) {
    let u = size / 24.0;
    let ctx = IconCanvas {
        painter,
        c,
        u,
        w,
        col: color,
    };

    match icon {
        // ── Navigation ──
        Icon::ChevronLeft => ctx.lucide("chevron-left"),
        Icon::ChevronRight => ctx.lucide("chevron-right"),
        Icon::ChevronDown => ctx.lucide("chevron-down"),
        Icon::ChevronUp => ctx.lucide("chevron-up"),
        Icon::ArrowRight => ctx.lucide("arrow-right"),

        // ── Zoom / search ──
        Icon::ZoomIn => ctx.lucide("zoom-in"),
        Icon::ZoomOut => ctx.lucide("zoom-out"),
        Icon::Search => ctx.lucide("search"),

        Icon::Fit => ctx.lucide("scan"),
        Icon::ActualSize => ctx.lucide("expand"),

        // ── Rotate ──
        Icon::RotateLeft => ctx.lucide("rotate-ccw"),
        Icon::RotateRight => ctx.lucide("rotate-cw"),
        Icon::Reset => ctx.lucide("refresh-ccw"),

        // ── Flip ──
        Icon::FlipH => ctx.lucide("flip-horizontal-2"),
        Icon::FlipV => ctx.lucide("flip-vertical-2"),

        // ── Fullscreen ──
        Icon::Fullscreen => ctx.lucide("maximize-2"),
        Icon::FullscreenExit => ctx.lucide("minimize-2"),

        // ── Window controls ──
        Icon::Minus => ctx.lucide("minus"),
        Icon::Maximize => ctx.lucide("square"),
        Icon::Restore => ctx.lucide("app-window"),
        Icon::Close => ctx.lucide("x"),

        // ── Theme ──
        Icon::Moon => ctx.lucide("moon"),
        Icon::Sun => ctx.lucide("sun"),

        // ── Folders ──
        Icon::Folder => ctx.lucide("folder"),
        Icon::FolderOpen => ctx.lucide("folder-open"),

        // ── Panels ──
        Icon::Grid => ctx.lucide("layout-grid"),
        Icon::ThumbPanel => ctx.lucide("panel-left"),
        Icon::InfoPanel => ctx.lucide("panel-right"),

        Icon::Image => ctx.lucide("image"),
        Icon::Layers => ctx.lucide("layers"),
        Icon::Info => ctx.lucide("info"),
        Icon::Check => ctx.lucide("check"),

        Icon::Copy => ctx.lucide("copy"),
        Icon::CopyFiles => ctx.lucide("files"),

        Icon::External => ctx.lucide("external-link"),
        Icon::Download => ctx.lucide("download"),
        Icon::Trash => ctx.lucide("trash-2"),

        Icon::Remove => ctx.lucide("circle-minus"),

        Icon::Star => ctx.lucide("star"),
        Icon::StarFilled => ctx.lucide_filled("star", color),

        Icon::Pin => ctx.lucide("pin"),
        Icon::Plus => ctx.lucide("plus"),

        Icon::More => ctx.lucide("ellipsis"),

        Icon::Drop => ctx.lucide("droplet"),
        Icon::Checker => ctx.lucide("grid-3x3"),

        Icon::Page => ctx.lucide("file"),
        Icon::FileText => ctx.lucide("file-text"),

        Icon::Eye => ctx.lucide("eye"),
        Icon::EyeOff => ctx.lucide("eye-off"),

        Icon::Keyboard => ctx.lucide("keyboard"),

        Icon::Wallpaper => ctx.lucide("wallpaper"),
        Icon::Aperture => ctx.lucide("aperture"),
        Icon::Edit => ctx.lucide("pencil"),
        Icon::Ps => ctx.lucide("pen-tool"),
        Icon::Settings => ctx.lucide("settings"),
        Icon::Lock => ctx.lucide("lock"),
    }
}
