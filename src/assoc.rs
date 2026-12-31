//! Windows 默认看图器底层集成（全部走 HKCU，无需管理员权限，绝不篡改 UserChoice 哈希导致系统重置）：
//! 1. RegisteredApplications + Capabilities：让「KakaView」出现在 Windows「设置 → 默认应用」列表里。
//! 2. Applications\kakaview.exe：出现在右键「打开方式」列表，且全部格式都受支持。
//! 3. 每种格式独立 ProgID（KakaView.PSD / KakaView.AI / ...）+ 专属格式图标 + 右键「用 KakaView 查看」一级菜单。
//! 4. 一键打开微软官方「默认应用」设置页（LaunchAdvancedAssociationUI），由系统安全地写入默认关联。
use std::path::{Path, PathBuf};

use crate::decode;

/// 每种格式的展示名与图标分组编号（与 embed.rs 嵌入 exe 的 RT_GROUP_ICON 编号对应，从 2 开始）。
pub struct FormatDef {
    pub ext: &'static str,
    pub prog_id: &'static str,
    pub label: &'static str,
    pub icon_group_id: u16,
    pub is_common_image: bool,
}

pub const FORMAT_DEFS: &[FormatDef] = &[
    FormatDef {
        ext: "jpg",
        prog_id: "KakaView.JPG",
        label: "JPG 图像",
        icon_group_id: 2,
        is_common_image: true,
    },
    FormatDef {
        ext: "jpeg",
        prog_id: "KakaView.JPG",
        label: "JPG 图像",
        icon_group_id: 2,
        is_common_image: true,
    },
    FormatDef {
        ext: "png",
        prog_id: "KakaView.PNG",
        label: "PNG 图像",
        icon_group_id: 3,
        is_common_image: true,
    },
    FormatDef {
        ext: "bmp",
        prog_id: "KakaView.BMP",
        label: "位图图像",
        icon_group_id: 2,
        is_common_image: true,
    },
    FormatDef {
        ext: "gif",
        prog_id: "KakaView.GIF",
        label: "GIF 动图",
        icon_group_id: 4,
        is_common_image: true,
    },
    FormatDef {
        ext: "webp",
        prog_id: "KakaView.WEBP",
        label: "WebP 图像",
        icon_group_id: 2,
        is_common_image: true,
    },
    FormatDef {
        ext: "tif",
        prog_id: "KakaView.TIFF",
        label: "TIFF 图像",
        icon_group_id: 2,
        is_common_image: true,
    },
    FormatDef {
        ext: "tiff",
        prog_id: "KakaView.TIFF",
        label: "TIFF 图像",
        icon_group_id: 2,
        is_common_image: true,
    },
    FormatDef {
        ext: "ico",
        prog_id: "KakaView.ICO",
        label: "图标文件",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "psd",
        prog_id: "KakaView.PSD",
        label: "Photoshop 图像",
        icon_group_id: 5,
        is_common_image: false,
    },
    FormatDef {
        ext: "psb",
        prog_id: "KakaView.PSB",
        label: "Photoshop 大型文档",
        icon_group_id: 9,
        is_common_image: false,
    },
    FormatDef {
        ext: "pdf",
        prog_id: "KakaView.PDF",
        label: "PDF 文档",
        icon_group_id: 6,
        is_common_image: false,
    },
    FormatDef {
        ext: "ai",
        prog_id: "KakaView.AI",
        label: "Illustrator 文件",
        icon_group_id: 7,
        is_common_image: false,
    },
    FormatDef {
        ext: "eps",
        prog_id: "KakaView.EPS",
        label: "EPS 矢量文件",
        icon_group_id: 8,
        is_common_image: false,
    },
    FormatDef {
        ext: "svg",
        prog_id: "KakaView.SVG",
        label: "SVG 矢量图",
        icon_group_id: 10,
        is_common_image: false,
    },
    FormatDef {
        ext: "tga",
        prog_id: "KakaView.TGA",
        label: "TGA 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "hdr",
        prog_id: "KakaView.HDR",
        label: "HDR 高动态图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "exr",
        prog_id: "KakaView.EXR",
        label: "OpenEXR 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "qoi",
        prog_id: "KakaView.QOI",
        label: "QOI 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "dds",
        prog_id: "KakaView.DDS",
        label: "DDS 纹理图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "pbm",
        prog_id: "KakaView.PNM",
        label: "PNM 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "pgm",
        prog_id: "KakaView.PNM",
        label: "PNM 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "ppm",
        prog_id: "KakaView.PNM",
        label: "PNM 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "cr2",
        prog_id: "KakaView.CR2",
        label: "佳能 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "cr3",
        prog_id: "KakaView.CR3",
        label: "佳能 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "nef",
        prog_id: "KakaView.NEF",
        label: "尼康 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "nrw",
        prog_id: "KakaView.NRW",
        label: "尼康 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "arw",
        prog_id: "KakaView.ARW",
        label: "索尼 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "dng",
        prog_id: "KakaView.DNG",
        label: "DNG RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "orf",
        prog_id: "KakaView.ORF",
        label: "奥之心 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "rw2",
        prog_id: "KakaView.RW2",
        label: "松下 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "raf",
        prog_id: "KakaView.RAF",
        label: "富士 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "pef",
        prog_id: "KakaView.PEF",
        label: "宾得 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "srw",
        prog_id: "KakaView.SRW",
        label: "三星 RAW 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "heic",
        prog_id: "KakaView.HEIC",
        label: "HEIC 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "heif",
        prog_id: "KakaView.HEIF",
        label: "HEIF 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
    FormatDef {
        ext: "avif",
        prog_id: "KakaView.AVIF",
        label: "AVIF 图像",
        icon_group_id: 2,
        is_common_image: false,
    },
];

/// 与解码层 `ALL_SUPPORTED_EXTS` 同源的全部可打开扩展名（用于 SupportedTypes 与默认格式统计）。
pub const ALL_EXTS: &[&str] = decode::ALL_SUPPORTED_EXTS;

pub struct FormatGroup {
    pub label: &'static str,
    pub exts: &'static [&'static str],
}

pub const FORMAT_GROUPS: &[FormatGroup] = &[
    FormatGroup { label: "JPG / JPEG", exts: &["jpg", "jpeg"] },
    FormatGroup { label: "PNG", exts: &["png"] },
    FormatGroup { label: "GIF", exts: &["gif"] },
    FormatGroup { label: "WebP", exts: &["webp"] },
    FormatGroup { label: "TIFF", exts: &["tif", "tiff"] },
    FormatGroup { label: "PSD / PSB", exts: &["psd", "psb"] },
    FormatGroup { label: "PDF", exts: &["pdf"] },
    FormatGroup { label: "AI", exts: &["ai"] },
    FormatGroup { label: "EPS", exts: &["eps"] },
    FormatGroup { label: "SVG", exts: &["svg"] },
    FormatGroup {
        label: "HEIC / HEIF / AVIF",
        exts: &["heic", "heif", "avif"],
    },
    FormatGroup {
        label: "相机 RAW",
        exts: &["cr2", "cr3", "nef", "nrw", "arw", "dng", "orf", "rw2", "raf", "pef", "srw"],
    },
    FormatGroup {
        label: "其他位图（BMP/ICO/TGA/HDR 等）",
        exts: &["bmp", "ico", "tga", "dds", "qoi", "hdr", "exr", "pbm", "pgm", "ppm"],
    },
];

fn normalize_ext(ext: &str) -> String {
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

pub fn format_def_for(ext: &str) -> Option<&'static FormatDef> {
    let key = normalize_ext(ext);
    FORMAT_DEFS.iter().find(|fd| fd.ext == key)
}

pub fn prog_id_for_ext(ext: &str) -> Option<&'static str> {
    format_def_for(ext).map(|fd| fd.prog_id)
}

/// 用户在设置中允许「本软件内打开/浏览」的全部受支持格式。
pub fn enabled_format_exts(cfg: &crate::config::AppConfig) -> Vec<&'static str> {
    ALL_EXTS
        .iter()
        .copied()
        .filter(|ext| cfg.is_format_enabled_in_app(ext))
        .collect()
}

const APP_REG_NAME: &str = "kakaview.exe";
const PROG_BASE: &str = r"Software\Classes";
const REG_APP_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\App Paths\kakaview.exe";

/// 资源管理器内容缩略图（IThumbnailProvider）处理器：
/// 独立 COM DLL `assets/kakaview_thumb.dll`，注册到 PSD/PSB/AI/PDF 等格式的 ShellEx。
const THUMB_CLSID: &str = "{D22D8B07-064F-463A-B34D-D2E60CAB1132}";
const THUMB_SHELL_EX_GUID: &str = "{E357FCCD-A995-4576-B01F-234630154E96}";
/// 资源管理器缩略图接管格式：设计/文档类 + KakaView 有明确预览实现的格式。
/// 普通图片（jpg/png/gif/webp）与 RAW/HEIC 交给系统或第三方看图器处理器，避免抢系统默认。
const THUMB_EXTS: &[&str] = &["psd", "psb", "ai", "pdf", "eps", "svg", "tif", "tiff"];
const THUMB_DLL_REL: &str = r"assets\kakaview_thumb.dll";
const THUMB_BACKUP_KEY: &str = r"Software\KakaView\ThumbHandlerBackup";

fn current_exe_str() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{e}"))?;
    Ok(exe.to_string_lossy().to_string())
}

fn default_icon_for(icon_group_id: u16, exe_str: &str) -> String {
    if icon_group_id <= 1 {
        format!("\"{exe_str}\",0")
    } else {
        format!("\"{exe_str}\",-{}", icon_group_id)
    }
}

fn write_progid(hkcu: &winreg::RegKey, fd: &FormatDef, exe_str: &str) -> Result<(), String> {
    let base = format!(r"{PROG_BASE}\{}", fd.prog_id);
    let (k, _) = hkcu.create_subkey(&base).map_err(|e| e.to_string())?;
    k.set_value("", &fd.label).map_err(|e| e.to_string())?;
    k.set_value("FriendlyTypeName", &fd.label).ok();

    let icon_str = default_icon_for(fd.icon_group_id, exe_str);
    let (ik, _) = hkcu
        .create_subkey(format!(r"{base}\DefaultIcon"))
        .map_err(|e| e.to_string())?;
    ik.set_value("", &icon_str).map_err(|e| e.to_string())?;

    let (sk, _) = hkcu
        .create_subkey(format!(r"{base}\shell\open"))
        .map_err(|e| e.to_string())?;
    sk.set_value("FriendlyAppName", &"KakaView").ok();
    sk.set_value("Icon", &icon_str).ok();
    let (ck, _) = hkcu
        .create_subkey(format!(r"{base}\shell\open\command"))
        .map_err(|e| e.to_string())?;
    ck.set_value("", &format!("\"{exe_str}\" \"%1\""))
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn set_open_with_progids(
    hkcu: &winreg::RegKey,
    fd: &FormatDef,
    enabled: bool,
) -> Result<(), String> {
    let ow_path = format!(r"{PROG_BASE}\.{}\OpenWithProgids", fd.ext);
    if enabled {
        let (ow, _) = hkcu.create_subkey(&ow_path).map_err(|e| e.to_string())?;
        ow.set_value(fd.prog_id, &"").map_err(|e| e.to_string())?;
    } else if let Ok(ow) = hkcu.open_subkey_with_flags(&ow_path, winreg::enums::KEY_SET_VALUE) {
        ow.delete_value(fd.prog_id).ok();
    }
    Ok(())
}

fn app_reg_names(exe_str: &str) -> Vec<String> {
    let mut names = vec![APP_REG_NAME.to_string()];
    if let Some(actual_name) = Path::new(exe_str)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        && !names.iter().any(|n| n.eq_ignore_ascii_case(&actual_name))
    {
        names.push(actual_name);
    }
    names
}

/// 写 App Paths、Applications 打开命令、Capabilities 基本信息与 RegisteredApplications（不写具体格式）。
fn write_app_shell_commands(
    hkcu: &winreg::RegKey,
    exe_str: &str,
    app_names: &[String],
) -> Result<(), String> {
    let (ap, _) = hkcu.create_subkey(REG_APP_KEY).map_err(|e| e.to_string())?;
    ap.set_value("", &exe_str).map_err(|e| e.to_string())?;
    ap.set_value(
        "Path",
        &PathBuf::from(exe_str)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
    )
    .ok();

    let icon_str = format!("\"{exe_str}\",0");
    let (ra, _) = hkcu
        .create_subkey("Software\\RegisteredApplications")
        .map_err(|e| e.to_string())?;

    for app_name in app_names {
        let app_key = format!(r"{PROG_BASE}\Applications\{app_name}");
        let (ak, _) = hkcu.create_subkey(&app_key).map_err(|e| e.to_string())?;
        ak.set_value("FriendlyAppName", &"KakaView")
            .map_err(|e| e.to_string())?;
        ak.set_value("Icon", &icon_str).ok();
        let (cmd, _) = hkcu
            .create_subkey(format!(r"{app_key}\shell\open\command"))
            .map_err(|e| e.to_string())?;
        cmd.set_value("", &format!("\"{exe_str}\" \"%1\""))
            .map_err(|e| e.to_string())?;

        let (ck, _) = hkcu
            .create_subkey(format!(r"{app_key}\Capabilities"))
            .map_err(|e| e.to_string())?;
        ck.set_value("ApplicationName", &"KakaView")
            .map_err(|e| e.to_string())?;
        ck.set_value("ApplicationDescription", &"KakaView 看图器")
            .ok();
        ck.set_value("ApplicationIcon", &icon_str).ok();

        ra.set_value(
            app_name,
            &format!(r"Software\Classes\Applications\{app_name}\Capabilities"),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 只让 `exts` 出现在 SupportedTypes 与 Capabilities\FileAssociations，其余支持格式移除对应声明。
fn write_capabilities_for_exts(
    hkcu: &winreg::RegKey,
    app_names: &[String],
    exts: &[&str],
) -> Result<(), String> {
    for app_name in app_names {
        let app_key = format!(r"{PROG_BASE}\Applications\{app_name}");
        let (st, _) = hkcu
            .create_subkey(format!(r"{app_key}\SupportedTypes"))
            .map_err(|e| e.to_string())?;
        let (fa, _) = hkcu
            .create_subkey(format!(r"{app_key}\Capabilities\FileAssociations"))
            .map_err(|e| e.to_string())?;

        for ext in ALL_EXTS {
            let enabled = exts.contains(ext);
            let value_name = format!(".{ext}");
            if enabled {
                if let Some(fd) = format_def_for(ext) {
                    fa.set_value(&value_name, &fd.prog_id)
                        .map_err(|e| e.to_string())?;
                }
                st.set_value(&value_name, &"").map_err(|e| e.to_string())?;
            } else {
                let _ = fa.delete_value(&value_name);
                let _ = st.delete_value(&value_name);
            }
        }
    }
    Ok(())
}

fn register_app_paths(exe_str: &str) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
    let app_names = app_reg_names(exe_str);
    write_app_shell_commands(&hkcu, exe_str, &app_names)?;
    write_capabilities_for_exts(&hkcu, &app_names, ALL_EXTS)
}
/// 注册一级右键菜单（所有文件右键出现“用 KakaView 查看”+ 子菜单 + 文件夹右键查看此文件夹）。
pub fn register_context_menu() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let exe_str = current_exe_str()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let icon_str = format!("\"{exe_str}\",0");

    // 1. 直接挂一级菜单项“用 KakaView 查看”（点开即用，不搞二级子菜单，最顺手）
    let shell_key = r"Software\Classes\*\shell\KakaView";
    let (k, _) = hkcu
        .create_subkey(shell_key)
        .map_err(|e| format!("写入右键菜单失败：{e}"))?;
    k.set_value("", &"用 KakaView 查看")
        .map_err(|e| e.to_string())?;
    k.set_value("Icon", &icon_str).map_err(|e| e.to_string())?;
    let (ck, _) = hkcu
        .create_subkey(format!(r"{shell_key}\command"))
        .map_err(|e| e.to_string())?;
    ck.set_value("", &format!("\"{exe_str}\" \"%1\""))
        .map_err(|e| e.to_string())?;

    // 2. Directory（右键文件夹本身）
    for dir_root in [
        r"Software\Classes\Directory\shell\KakaView",
        r"Software\Classes\Folder\shell\KakaView",
    ] {
        let (dk, _) = hkcu.create_subkey(dir_root).map_err(|e| e.to_string())?;
        dk.set_value("", &"用 KakaView 浏览此文件夹")
            .map_err(|e| e.to_string())?;
        dk.set_value("Icon", &icon_str).map_err(|e| e.to_string())?;
        let (ck, _) = hkcu
            .create_subkey(format!(r"{dir_root}\command"))
            .map_err(|e| e.to_string())?;
        ck.set_value("", &format!("\"{exe_str}\" \"%1\""))
            .map_err(|e| e.to_string())?;
    }
    // 3. Directory\Background（在文件夹空白处右键，查看当前文件夹内所有图片）
    {
        let bg = r"Software\Classes\Directory\Background\shell\KakaView";
        let (dk, _) = hkcu.create_subkey(bg).map_err(|e| e.to_string())?;
        dk.set_value("", &"用 KakaView 查看此文件夹图片")
            .map_err(|e| e.to_string())?;
        dk.set_value("Icon", &icon_str).map_err(|e| e.to_string())?;
        let (ck, _) = hkcu
            .create_subkey(format!(r"{bg}\command"))
            .map_err(|e| e.to_string())?;
        ck.set_value("", &format!("\"{exe_str}\" \"%V\""))
            .map_err(|e| e.to_string())?;
    }

    notify_assoc_changed();
    Ok(())
}

pub fn unregister_context_menu() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut errors = Vec::new();
    for key in [
        r"Software\Classes\*\shell\KakaView",
        r"Software\Classes\Directory\shell\KakaView",
        r"Software\Classes\Folder\shell\KakaView",
        r"Software\Classes\Directory\Background\shell\KakaView",
    ] {
        if let Err(e) = hkcu.delete_subkey_all(key)
            && !reg_not_found(&e)
        {
            errors.push(format!("删除 {key} 失败：{e}"));
        }
    }
    notify_assoc_changed();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

pub fn is_context_menu_registered() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Classes\*\shell\KakaView")
        .is_ok()
}

fn thumbnail_dll_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(dir.join(THUMB_DLL_REL))
}

fn thumb_shell_ex_key(ext: &str) -> String {
    format!(r"{PROG_BASE}\.{ext}\ShellEx\{THUMB_SHELL_EX_GUID}")
}

fn is_own_thumb_clsid(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case(THUMB_CLSID)
}

fn read_default_opt(key: &winreg::RegKey, path: &str) -> Option<String> {
    key.open_subkey(path)
        .ok()
        .and_then(|k| k.get_value::<String, _>("").ok())
}

fn permission_denied(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(5) || e.kind() == std::io::ErrorKind::PermissionDenied
}

/// 在 `shell_root`（机器级 HKLM）写入缩略图 COM 类与各扩展名 ShellEx。
/// 被覆盖的原有 ShellEx 处理器备份到 `backup_root`（用户级 HKCU）的
/// `Software\KakaView\ThumbHandlerBackup`，注销时恢复。
fn register_thumbnail_under(
    shell_root: &winreg::RegKey,
    backup_root: &winreg::RegKey,
    dll_str: &str,
) -> std::io::Result<()> {
    let clsid_key = format!(r"{PROG_BASE}\CLSID\{THUMB_CLSID}");
    let (clsid, _) = shell_root.create_subkey(&clsid_key)?;
    clsid.set_value("", &"KakaView 缩略图处理器")?;
    let (inproc, _) = shell_root.create_subkey(format!(r"{clsid_key}\InprocServer32"))?;
    inproc.set_value("", &dll_str)?;
    inproc.set_value("ThreadingModel", &"Apartment")?;

    for ext in THUMB_EXTS {
        let shell_ex = thumb_shell_ex_key(ext);
        let existing = read_default_opt(shell_root, &shell_ex);
        if let Some(prev) = existing
            && !prev.trim().is_empty()
            && !is_own_thumb_clsid(&prev)
        {
            let backup_path = format!(r"{THUMB_BACKUP_KEY}\.{ext}");
            if backup_root.open_subkey(&backup_path).is_err()
                && let Ok((bk, _)) = backup_root.create_subkey(THUMB_BACKUP_KEY)
            {
                let _ = bk.set_value(&format!(".{ext}"), &prev);
            }
        }
        let (k, _) = shell_root.create_subkey(&shell_ex)?;
        k.set_value("", &THUMB_CLSID)?;
    }
    Ok(())
}

/// 恢复 `shell_root` 下的缩略图注册：只撤销指向本程序 CLSID 的 ShellEx 值
/// （有备份则恢复原处理器），清理 `backup_root` 中的备份，最后删除自己的 CLSID 键。
fn unregister_thumbnail_under(
    shell_root: &winreg::RegKey,
    backup_root: &winreg::RegKey,
    backup_key: &str,
) -> Vec<String> {
    let mut errors = Vec::new();
    for ext in THUMB_EXTS {
        let shell_ex = thumb_shell_ex_key(ext);
        if read_default_opt(shell_root, &shell_ex).as_deref().is_some_and(is_own_thumb_clsid) {
            let backup = read_default_opt(backup_root, &format!(r"{backup_key}\.{ext}"))
                .filter(|v| !v.trim().is_empty() && !is_own_thumb_clsid(v));
            let result = match backup {
                Some(prev) => shell_root
                    .open_subkey_with_flags(&shell_ex, winreg::enums::KEY_SET_VALUE)
                    .and_then(|k| k.set_value("", &prev)),
                None => shell_root
                    .open_subkey_with_flags(&shell_ex, winreg::enums::KEY_SET_VALUE)
                    .and_then(|k| k.delete_value("")),
            };
            if let Err(e) = result
                && !reg_not_found(&e)
            {
                errors.push(format!("恢复 .{ext} 缩略图注册失败：{e}"));
            }
        }
        if let Ok(bk) =
            backup_root.open_subkey_with_flags(backup_key, winreg::enums::KEY_SET_VALUE)
        {
            let name = format!(".{ext}");
            if let Err(e) = bk.delete_value(&name)
                && !reg_not_found(&e)
            {
                errors.push(format!("删除 {name} 缩略图备份失败：{e}"));
            }
        }
    }
    let _ = backup_root.delete_subkey(backup_key);

    let clsid_key = format!(r"{PROG_BASE}\CLSID\{THUMB_CLSID}");
    if let Err(e) = shell_root.delete_subkey_all(&clsid_key)
        && !reg_not_found(&e)
    {
        errors.push(format!("删除缩略图 CLSID 失败：{e}"));
    }
    errors
}

/// 注册资源管理器内容缩略图处理器（写入机器级 HKLM，需要管理员权限）。
///
/// Windows 的缩略图提取进程只加载机器级（HKLM）注册的 COM 类，HKCU 下的处理器会被忽略。
/// 覆盖前把原有 ShellEx 处理器备份到 HKCU 的 `Software\KakaView\ThumbHandlerBackup`，卸载时恢复。
/// 同目录没有 `assets\kakaview_thumb.dll`（开发态、未打包）时直接跳过。
pub fn register_thumbnail_handler() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let Some(dll) = thumbnail_dll_path() else {
        return Ok(());
    };
    if !dll.is_file() {
        return Ok(());
    }
    let dll_str = dll.to_string_lossy().to_string();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // 旧版本只写 HKCU，这里顺手清理，避免用户级空值遮住机器级注册。
    let _ = unregister_thumbnail_under(&hkcu, &hkcu, THUMB_BACKUP_KEY);
    // 备份也放在 HKLM：提权进程可能与当前用户 HKCU 不同（标准用户输入管理员凭据时），
    // 放机器级才能保证卸载时能恢复原处理器。
    register_thumbnail_under(&hklm, &hklm, &dll_str).map_err(|e| {
        if permission_denied(&e) {
            "需要管理员权限才能启用资源管理器缩略图".to_string()
        } else {
            format!("写入资源管理器缩略图处理器失败：{e}")
        }
    })?;
    notify_assoc_changed();
    Ok(())
}

/// 注销资源管理器缩略图处理器：恢复/删除 KakaView 写入的 ShellEx 值、
/// 备份的原处理器（例如 2345 看图王），并删除 CLSID 键。
pub fn unregister_thumbnail_handler() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut errors = unregister_thumbnail_under(&hklm, &hklm, THUMB_BACKUP_KEY);
    // 旧版本写在 HKCU 的注册与备份也一并清理。
    errors.extend(unregister_thumbnail_under(&hkcu, &hkcu, THUMB_BACKUP_KEY));
    // 便携卸载通常以普通权限运行，机器级键删不掉时用 UAC 提权再清一次。
    if !errors.is_empty() && !is_elevated() && hklm_thumb_leftover() {
        if elevate_unregister_thumbnail().is_ok() {
            let mut again = unregister_thumbnail_under(&hklm, &hklm, THUMB_BACKUP_KEY);
            errors.append(&mut again);
        }
    }
    notify_assoc_changed();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

fn is_elevated() -> bool {
    #[cfg(windows)]
    unsafe {
        windows::Win32::UI::Shell::IsUserAnAdmin().as_bool()
    }
    #[cfg(not(windows))]
    false
}

fn hklm_thumb_leftover() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let clsid = format!(r"{PROG_BASE}\CLSID\{THUMB_CLSID}");
    hklm.open_subkey(&clsid).is_ok()
        || THUMB_EXTS.iter().any(|ext| {
            read_default_opt(&hklm, &thumb_shell_ex_key(ext)).as_deref().is_some_and(is_own_thumb_clsid)
        })
}

/// 某个扩展当前生效的 ShellEx 缩略图处理器（先看 HKCU 再回退 HKLM，与 HKCR 合并顺序一致）。
fn effective_thumb_handler(
    hkcu: &winreg::RegKey,
    hklm: &winreg::RegKey,
    ext: &str,
) -> Option<String> {
    let shell_ex = thumb_shell_ex_key(ext);
    for root in [hkcu, hklm] {
        if let Some(v) = read_default_opt(root, &shell_ex)
            && !v.trim().is_empty()
        {
            return Some(v);
        }
    }
    None
}

/// 当前是否已经正确注册了 KakaView 缩略图处理器：机器级 CLSID 指向本程序目录里的 DLL，
/// 且所有接管扩展名的有效 ShellEx 处理器都指向本 CLSID。
pub fn is_thumbnail_handler_registered() -> bool {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let Some(dll) = thumbnail_dll_path() else {
        return false;
    };
    if !dll.is_file() {
        return false;
    }
    let expected = dll.to_string_lossy().to_string();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let inproc = format!(r"{PROG_BASE}\CLSID\{THUMB_CLSID}\InprocServer32");
    let Ok(key) = hklm.open_subkey(&inproc) else {
        return false;
    };
    let registered_dll = key.get_value::<String, _>("").unwrap_or_default();
    let threading = key.get_value::<String, _>("ThreadingModel").unwrap_or_default();
    if !registered_dll.eq_ignore_ascii_case(&expected)
        || !threading.eq_ignore_ascii_case("Apartment")
    {
        return false;
    }
    THUMB_EXTS.iter().all(|ext| {
        effective_thumb_handler(&hkcu, &hklm, ext).is_some_and(|v| is_own_thumb_clsid(&v))
    })
}

/// 以管理员身份（UAC 提权）运行当前程序的 `--register-thumb` 子命令，完成后返回。
pub fn elevate_register_thumbnail() -> Result<(), String> {
    run_elevated("--register-thumb")
}

/// 以管理员身份（UAC 提权）运行当前程序的 `--unregister-thumb` 子命令，完成后返回。
pub fn elevate_unregister_thumbnail() -> Result<(), String> {
    run_elevated("--unregister-thumb")
}

fn run_elevated(subcommand: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::WaitForSingleObject;
        use windows::Win32::UI::Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::PCWSTR;

        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let verb: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let params: Vec<u16> = subcommand
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe {
            ShellExecuteExW(&mut info).map_err(|e: windows::core::Error| {
                if e.code().0 == 0x800704C7u32 as i32 {
                    "已取消管理员授权".to_string()
                } else {
                    format!("无法请求管理员权限：{e}")
                }
            })?;
            if !info.hProcess.is_invalid() {
                let _ = WaitForSingleObject(info.hProcess, 60_000);
                let _ = CloseHandle(info.hProcess);
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("仅支持 Windows".into())
    }
}

/// 全量注册（默认看图器底层）：写能力声明、打开方式、专属图标 ProgID、OpenWithProgids、一级右键，并通知资源管理器刷新。
/// 注意：不直接改写 UserChoice（Windows 10/11 哈希保护，强改会被系统重置为 Edge/照片并弹警告）。

pub fn register_all_association(with_thumbnail: bool) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    let exe_str = current_exe_str()?;
    let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
    for fd in FORMAT_DEFS {
        write_progid(&hkcu, fd, &exe_str)?;
        set_open_with_progids(&hkcu, fd, true)?;
    }
    register_app_paths(&exe_str)?;
    register_context_menu()?;
    if with_thumbnail {
        // 缩略图注册写入机器级 HKLM，需要管理员权限；便携安装时可能无权限，
        // 这里尽力而为，失败的提权路径由设置页「启用缩略图」或安装程序（管理员）负责。
        let _ = register_thumbnail_handler();
    }
    notify_assoc_changed();
    Ok(())
}

/// 只维护「Windows 默认应用设置页」的能力声明（Capabilities / RegisteredApplications），
/// 绝不触碰右键 OpenWithProgids，也不修改 UserChoice。
pub fn register_default_candidates_for_cfg(cfg: &crate::config::AppConfig) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    let exe_str = current_exe_str()?;
    let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
    let app_names = app_reg_names(&exe_str);
    write_app_shell_commands(&hkcu, &exe_str, &app_names)?;
    for ext in enabled_format_exts(cfg) {
        if let Some(fd) = format_def_for(ext) {
            write_progid(&hkcu, fd, &exe_str)?;
        }
    }
    write_capabilities_for_exts(&hkcu, &app_names, &enabled_format_exts(cfg))?;
    notify_assoc_changed();
    Ok(())
}

/// 原地升级时刷新已注册的右键「打开方式」命令路径（不重写 OpenWithProgids 勾选，也不碰一级右键菜单）。
pub fn refresh_registered_open_with_paths() -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    let exe_str = current_exe_str()?;
    let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
    let app_names = app_reg_names(&exe_str);
    write_app_shell_commands(&hkcu, &exe_str, &app_names)?;
    for fd in FORMAT_DEFS {
        if open_with_progid_exists(&hkcu, fd.ext) {
            write_progid(&hkcu, fd, &exe_str)?;
        }
    }
    notify_assoc_changed();
    Ok(())
}

/// 为「选择软件…」准备传给系统打开方式窗口的文件路径：优先用目录里真实的样本文件，
/// 没有时生成一个占位文件（Windows 打开方式窗口只按扩展名匹配软件）。
pub fn sample_file_for_open_with(
    tmp_root: &Path,
    first_ext: &str,
    real_sample: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = real_sample.filter(|p| p.is_file()) {
        return Some(p.to_path_buf());
    }
    let ext = normalize_ext(first_ext);
    if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    std::fs::create_dir_all(tmp_root).ok()?;
    let path = tmp_root.join(format!("openwith-sample.{ext}"));
    if !path.is_file() && std::fs::write(&path, b"").is_err() {
        return None;
    }
    Some(path)
}

/// 批量设置一组扩展是否出现在右键「打开方式」与默认应用候选列表（只发一次资源管理器刷新广播）。
pub fn set_formats_open_with(exts: &[&str], enabled: bool) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    if exts.is_empty() {
        return Ok(());
    }
    for ext in exts {
        if format_def_for(ext).is_none() {
            return Err(format!("不支持的格式：.{}", normalize_ext(ext)));
        }
    }
    let exe_str = current_exe_str()?;
    let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
    let app_names = app_reg_names(&exe_str);
    write_app_shell_commands(&hkcu, &exe_str, &app_names)?;
    for ext in exts {
        let fd = format_def_for(ext).expect("checked above");
        write_progid(&hkcu, fd, &exe_str)?;
        set_open_with_progids(&hkcu, fd, enabled)?;
        set_capability_for_ext(&hkcu, &app_names, fd.ext, enabled)?;
    }
    notify_assoc_changed();
    Ok(())
}

fn set_capability_for_ext(
    hkcu: &winreg::RegKey,
    app_names: &[String],
    ext: &str,
    enabled: bool,
) -> Result<(), String> {
    for app_name in app_names {
        let app_key = format!(r"{PROG_BASE}\Applications\{app_name}");
        let (st, _) = hkcu
            .create_subkey(format!(r"{app_key}\SupportedTypes"))
            .map_err(|e| e.to_string())?;
        let (fa, _) = hkcu
            .create_subkey(format!(r"{app_key}\Capabilities\FileAssociations"))
            .map_err(|e| e.to_string())?;
        let value_name = format!(".{ext}");
        if enabled {
            st.set_value(&value_name, &"").map_err(|e| e.to_string())?;
            if let Some(fd) = format_def_for(ext) {
                fa.set_value(&value_name, &fd.prog_id)
                    .map_err(|e| e.to_string())?;
            }
        } else {
            let _ = st.delete_value(&value_name);
            let _ = fa.delete_value(&value_name);
        }
    }
    Ok(())
}

fn open_with_progid_exists(hkcu: &winreg::RegKey, ext: &str) -> bool {
    let key = normalize_ext(ext);
    let Some(pid) = prog_id_for_ext(&key) else {
        return false;
    };
    hkcu.open_subkey(format!(r"{PROG_BASE}\.{key}\OpenWithProgids"))
        .and_then(|ow| ow.get_raw_value(pid))
        .is_ok()
}

/// 某格式是否已在右键「打开方式」列表注册 KakaView（以 OpenWithProgids 为唯一数据源）。
pub fn is_format_open_with_registered(ext: &str) -> bool {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    open_with_progid_exists(&hkcu, ext)
}

fn reg_not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
        || matches!(e.raw_os_error(), Some(2 | 3 | 1018))
}

/// 彻底清除咔看写入的关联注册（不触碰其他程序关联）。真实写入/删除失败会汇总返回 Err。
pub fn unregister_all_association() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut errors: Vec<String> = Vec::new();

    if let Err(e) = unregister_context_menu() {
        errors.push(format!("右键菜单：{e}"));
    }
    if let Err(e) = unregister_thumbnail_handler() {
        errors.push(format!("缩略图处理器：{e}"));
    }
    for fd in FORMAT_DEFS {
        let prog_path = format!(r"{PROG_BASE}\{}", fd.prog_id);
        if let Err(e) = hkcu.delete_subkey_all(&prog_path)
            && !reg_not_found(&e)
        {
            errors.push(format!("删除 {prog_path} 失败：{e}"));
        }
        let ow_path = format!(r"{PROG_BASE}\.{}\OpenWithProgids", fd.ext);
        match hkcu.open_subkey_with_flags(&ow_path, winreg::enums::KEY_SET_VALUE) {
            Ok(ow) => {
                if let Err(e) = ow.delete_value(fd.prog_id)
                    && !reg_not_found(&e)
                {
                    errors.push(format!("删除 {ow_path} 的 {} 值失败：{e}", fd.prog_id));
                }
            }
            Err(e) if reg_not_found(&e) => {}
            Err(e) => errors.push(format!("打开 {ow_path} 失败：{e}")),
        }
    }

    let app_names = current_exe_str()
        .map(|exe| app_reg_names(&exe))
        .unwrap_or_else(|_| vec![APP_REG_NAME.to_string()]);

    for app_name in &app_names {
        let app_key = format!(r"{PROG_BASE}\Applications\{app_name}");
        if let Err(e) = hkcu.delete_subkey_all(&app_key)
            && !reg_not_found(&e)
        {
            errors.push(format!("删除 {app_key} 失败：{e}"));
        }
        if app_name.eq_ignore_ascii_case(APP_REG_NAME) {
            if let Err(e) = hkcu.delete_subkey_all(REG_APP_KEY)
                && !reg_not_found(&e)
            {
                errors.push(format!("删除 {REG_APP_KEY} 失败：{e}"));
            }
        }
    }

    match hkcu.open_subkey_with_flags(
        r"Software\RegisteredApplications",
        winreg::enums::KEY_SET_VALUE,
    ) {
        Ok(ra) => {
            for app_name in &app_names {
                if let Err(e) = ra.delete_value(app_name)
                    && !reg_not_found(&e)
                {
                    errors.push(format!(
                        "删除 RegisteredApplications 的 {app_name} 值失败：{e}"
                    ));
                }
            }
        }
        Err(e) if reg_not_found(&e) => {}
        Err(e) => errors.push(format!("打开 RegisteredApplications 失败：{e}")),
    }

    notify_assoc_changed();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

fn notify_assoc_changed() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// 查询某个扩展当前「用户级默认应用」的 ProgID（走 Windows 官方 `IApplicationAssociationRegistration`，
/// 与 Explorer 双击实际使用的 UserChoice 一致；无用户级默认时回退系统类关联）。
pub fn current_default_progid(ext: &str) -> Option<String> {
    let key = normalize_ext(ext);
    if key.is_empty() {
        return None;
    }
    let ext_str = format!(".{key}");
    let ext_w: Vec<u16> = ext_str.encode_utf16().chain(std::iter::once(0)).collect();
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, COINIT_APARTMENTTHREADED,
            CoTaskMemFree,
        };
        use windows::Win32::UI::Shell::{
            AL_USER, AT_FILEEXTENSION, ApplicationAssociationRegistration,
            IApplicationAssociationRegistration,
        };
        use windows::core::{Interface, PCWSTR};

        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(reg) = CoCreateInstance::<Option<&windows::core::IUnknown>, IApplicationAssociationRegistration>(
            &ApplicationAssociationRegistration,
            None,
            CLSCTX_INPROC_SERVER,
        ) {
            if let Ok(pwstr) = reg.QueryCurrentDefault(PCWSTR(ext_w.as_ptr()), AT_FILEEXTENSION, AL_USER) {
                let s = pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pwstr.as_ptr() as *const core::ffi::c_void));
                if !s.trim().is_empty() {
                    return Some(s.trim().to_string());
                }
            }
        }
        let _ = IApplicationAssociationRegistration::IID;
    }
    current_fallback_progid(&ext_w)
}

fn current_fallback_progid(ext_w: &[u16]) -> Option<String> {
    use windows::Win32::UI::Shell::{ASSOCF_NONE, ASSOCSTR_PROGID, AssocQueryStringW};
    use windows::core::{PCWSTR, PWSTR};
    unsafe {
        let mut len: u32 = 256;
        let mut buf = vec![0u16; 256];
        let hr = AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_PROGID,
            PCWSTR(ext_w.as_ptr()),
            PCWSTR::null(),
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        );
        if hr.is_ok() && len > 0 {
            let slice = &buf[..(len as usize).min(256)];
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let s = String::from_utf16_lossy(&slice[..end]);
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
    }
    None
}

/// 读取系统级（非 UserChoice）扩展默认 ProgID：HKCU\Software\Classes 优先，其次 HKLM\Software\Classes（即 HKCR 默认）。
fn class_default_progid(ext: &str) -> Option<String> {
    let key = normalize_ext(ext);
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let hklm = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
    for root in [&hkcu, &hklm] {
        if let Ok(k) = root.open_subkey(format!(r"{PROG_BASE}\.{key}"))
            && let Ok(v) = k.get_value::<String, _>("")
            && !v.trim().is_empty()
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

pub fn progid_is_kakaview(p: &str) -> bool {
    if p.starts_with("KakaView.") {
        return true;
    }
    p.split_once('\\')
        .is_some_and(|(dir, name)| {
            dir.eq_ignore_ascii_case("Applications") && name.eq_ignore_ascii_case(APP_REG_NAME)
        })
}

pub fn is_kakaview_default(ext: &str) -> bool {
    current_default_progid(ext)
        .map(|p| progid_is_kakaview(&p))
        .unwrap_or(false)
}

/// 纯逻辑决策：取消「本软件内」时，对某扩展的类默认 ProgID 应做什么处理？
/// 返回 `Some(Some(prog_id))` 表示把类默认写到 `prog_id`（非 KakaView），`Some(None)` 表示清空类默认（下次双击弹系统打开方式），
/// `None` 表示保持原有非 KakaView 类默认不动（例如 `.ai` 原本就是 Illustrator）。
fn class_default_override_for_release(
    class_default: Option<&str>,
    other_candidate: Option<&str>,
) -> Option<Option<String>> {
    match class_default {
        Some(pid) if !progid_is_kakaview(pid) => None,
        _ => Some(other_candidate.map(str::to_string)),
    }
}

/// 当某格式仍默认由 KakaView 打开而用户取消了「本软件内」勾选时调用：
/// 删除用户级 `UserChoice` 键（Windows 给卸载程序开放的标准清理权限，不篡改哈希值），让系统双击回退到其它软件。
/// 若该扩展的系统类默认本身也是 KakaView，则一并把类默认改到 `OpenWithProgids` 里的其它软件（找不到则清空，弹系统打开方式）。
pub fn release_kakaview_defaults_for_disabled(cfg: &crate::config::AppConfig) -> usize {
    let mut released = 0usize;
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    for ext in ALL_EXTS {
        if cfg.is_format_enabled_in_app(ext) || !is_kakaview_default(ext) {
            continue;
        }
        let uc_path = format!(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.{ext}\UserChoice"
        );
        let deleted = hkcu.delete_subkey_all(&uc_path).is_ok();
        let class_def = class_default_progid(ext);
        let other = find_non_kakaview_open_with_prog(&hkcu, ext);
        let mut wrote_class = false;
        if let Some(target) = class_default_override_for_release(class_def.as_deref(), other.as_deref())
            && let Ok((k, _)) = hkcu.create_subkey(format!(r"{PROG_BASE}\.{ext}"))
        {
            let val = target.unwrap_or_default();
            if k.set_value("", &val).is_ok() {
                wrote_class = true;
            }
        }
        if deleted || wrote_class {
            released += 1;
        }
    }
    if released > 0 {
        notify_assoc_changed();
    }
    released
}
fn find_non_kakaview_open_with_prog(hkcu: &winreg::RegKey, ext: &str) -> Option<String> {
    let ok = hkcu
        .open_subkey(format!(r"{PROG_BASE}\.{}\OpenWithProgids", normalize_ext(ext)))
        .ok()?;
    ok.enum_values()
        .filter_map(|item| item.ok())
        .map(|(name, _)| name)
        .find(|name| !name.is_empty() && !progid_is_kakaview(name))
}

/// 某扩展当前默认程序的友好名称（优先用真实默认 ProgID 的 `FriendlyAppName` / 命令，避免哈希失效时的误报）。
pub fn current_default_app_name(ext: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{ASSOCF_NONE, ASSOCSTR_FRIENDLYAPPNAME, AssocQueryStringW};
    use windows::core::{PCWSTR, PWSTR};
    let ext_w: Vec<u16> = format!(".{}", normalize_ext(ext))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    if let Some(pid) = current_default_progid(ext) {
        if progid_is_kakaview(&pid) {
            return Some("KakaView".to_string());
        }
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        if let Ok(k) = hkcu.open_subkey(format!(r"{PROG_BASE}\{pid}"))
            && let Ok(friendly) = k.get_value::<String, _>("FriendlyAppName")
            && !friendly.trim().is_empty()
        {
            return Some(friendly.trim().to_string());
        }
        if let Ok(k) = hkcu.open_subkey(format!(r"{PROG_BASE}\{pid}\shell\open"))
            && let Ok(friendly) = k.get_value::<String, _>("FriendlyAppName")
            && !friendly.trim().is_empty()
        {
            return Some(friendly.trim().to_string());
        }
        if let Ok(k) = hkcu.open_subkey(format!(r"{PROG_BASE}\{pid}"))
            && let Ok(label) = k.get_value::<String, _>("")
            && !label.trim().is_empty()
        {
            return Some(label.trim().to_string());
        }
        return pid
            .strip_prefix("Applications\\")
            .unwrap_or(&pid)
            .rsplit(['\\', '.'])
            .next()
            .map(|s| s.to_string());
    }
    unsafe {
        let mut len: u32 = 256;
        let mut buf = vec![0u16; 256];
        let hr = AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_FRIENDLYAPPNAME,
            PCWSTR(ext_w.as_ptr()),
            PCWSTR::null(),
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        );
        if hr.is_ok() && len > 0 {
            let slice = &buf[..(len as usize).min(256)];
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let s = String::from_utf16_lossy(&slice[..end]).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

/// 调用微软官方接口打开「咔看」的默认应用设置页（Windows 10 1703+）。
/// 先确保 Capabilities 已注册，然后调用 IApplicationAssociationRegistrationUI::LaunchAdvancedAssociationUI。
pub fn launch_system_default_settings() -> Result<(), String> {
    #[cfg(windows)]
    {
        // Windows 10/11 对纯 HKCU 注册的桌面程序调用 LaunchAdvancedAssociationUI 只会弹一个
        // 带全屏灰罩的通用提示框（“请转到 设置>应用>默认应用”），且模态阻塞 UI 线程、内容常渲染不出来。
        // 直接打开系统「设置 → 应用 → 默认应用」页最干净可靠，由用户亲自确认（绝不偷改 UserChoice）。
        open_settings_default_apps_fallback()
    }
    #[cfg(not(windows))]
    {
        Err("仅支持 Windows".into())
    }
}

/// 打开系统“设置 → 默认应用”并尽量直接定位到 KakaView 条目；失败回退通用默认应用页。
pub fn open_settings_default_apps_fallback() -> Result<(), String> {
    // APP_REG_NAME（RegisteredApplications 下注册的名称）为 "kakaview.exe"（HKCU 写入）
    for uri in [
        "ms-settings:defaultapps?registeredAppUser=kakaview.exe",
        "ms-settings:defaultapps?registeredAppMachine=kakaview.exe",
    ] {
        if crate::platform::open_url(uri).is_ok() {
            return Ok(());
        }
    }
    crate::platform::open_url("ms-settings:defaultapps").map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_exts_match_supported_and_format_defs() {
        assert_eq!(ALL_EXTS, decode::ALL_SUPPORTED_EXTS);
        assert_eq!(ALL_EXTS.len(), decode::ALL_SUPPORTED_EXTS.len());
        for ext in ALL_EXTS {
            assert!(
                FORMAT_DEFS.iter().any(|fd| fd.ext == *ext),
                "缺少扩展名 .{ext} 的 ProgID 定义"
            );
        }
        assert!(ALL_EXTS.contains(&"cr3"));
        assert!(ALL_EXTS.contains(&"heic"));
        assert!(ALL_EXTS.contains(&"avif"));
        assert!(ALL_EXTS.contains(&"psd"));
        assert!(ALL_EXTS.contains(&"pdf"));
    }

    #[test]
    fn format_groups_cover_all_exts_exactly_once() {
        let mut seen = std::collections::HashSet::new();
        for group in FORMAT_GROUPS {
            assert!(!group.exts.is_empty());
            for ext in group.exts {
                assert!(ALL_EXTS.contains(ext), "未知扩展 .{ext}");
                assert!(seen.insert(*ext), "扩展 .{ext} 在分组中重复");
            }
        }
        assert_eq!(seen.len(), ALL_EXTS.len());
        for ext in ALL_EXTS {
            assert!(seen.contains(ext), "扩展 .{ext} 未归入任何分组");
        }
    }

    #[test]
    fn format_def_lookup_and_enabled_exts_respect_config() {
        assert_eq!(format_def_for(".PSD").map(|fd| fd.prog_id), Some("KakaView.PSD"));
        assert_eq!(prog_id_for_ext("Jpg"), Some("KakaView.JPG"));
        assert!(format_def_for("unknownext").is_none());
        assert_eq!(enabled_format_exts(&crate::config::AppConfig::default()).len(), ALL_EXTS.len());

        let mut cfg = crate::config::AppConfig::default();
        cfg.set_format_enabled_in_app(".ai", false);
        cfg.set_format_enabled_in_app("PDF", false);
        let enabled = enabled_format_exts(&cfg);
        assert!(!enabled.contains(&"ai"));
        assert!(!enabled.contains(&"pdf"));
        assert_eq!(enabled.len(), ALL_EXTS.len() - 2);
    }

    #[test]
    fn sample_file_for_open_with_prefers_real_file_and_falls_back_to_placeholder() {
        let dir = std::env::temp_dir().join(format!(
            "kakaview-assoc-sample-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let real_dir = dir.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("art.ai");
        std::fs::write(&real, b"%PDF-1.4").unwrap();
        assert_eq!(
            sample_file_for_open_with(&dir.join("tmp"), "ai", Some(&real)),
            Some(real)
        );
        let placeholder = sample_file_for_open_with(&dir.join("tmp"), "AI", None).unwrap();
        assert!(placeholder.is_file());
        assert_eq!(
            placeholder.extension().and_then(|e| e.to_str()),
            Some("ai")
        );
        assert_eq!(std::fs::metadata(&placeholder).unwrap().len(), 0);
        assert!(sample_file_for_open_with(&dir.join("tmp"), "a/b", None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progid_matching_covers_prog_and_app_reg_names() {
        assert!(progid_is_kakaview("KakaView.AI"));
        assert!(progid_is_kakaview("Applications\\kakaview.exe"));
        assert!(progid_is_kakaview("applications\\KAKAVIEW.EXE"));
        assert!(!progid_is_kakaview("Photoshop.ai"));
        assert!(!progid_is_kakaview("Applications\\other_kakaview.exe"));
    }

    #[test]
    fn class_default_override_keeps_other_apps_and_only_replaces_kakaview() {
        assert_eq!(
            class_default_override_for_release(Some("Adobe.Illustrator.29"), Some("Other.App")),
            None,
            "existing Illustrator class default must be preserved"
        );
        assert_eq!(
            class_default_override_for_release(Some("KakaView.AI"), Some("Adobe.Illustrator.29")),
            Some(Some("Adobe.Illustrator.29".to_string()))
        );
        assert_eq!(
            class_default_override_for_release(None, None),
            Some(None)
        );
    }

    #[test]
    fn find_non_kakaview_open_with_prog_picks_other_app() {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let ext = "kvqautestpickprog";
        let path = format!(r"{PROG_BASE}\.{ext}\OpenWithProgids");
        if let Ok((k, _)) = hkcu.create_subkey(&path) {
            k.set_value("KakaView.AI", &"").unwrap();
            k.set_value("Adobe.Illustrator.29", &"").unwrap();
            let got = find_non_kakaview_open_with_prog(&hkcu, ext);
            assert_eq!(got.as_deref(), Some("Adobe.Illustrator.29"));
            hkcu.delete_subkey_all(format!(r"{PROG_BASE}\.{ext}")).ok();
        }
    }

    #[test]
    fn not_found_errors_are_ignored_only_for_missing() {
        assert!(reg_not_found(&std::io::Error::from_raw_os_error(2)));
        assert!(!reg_not_found(&std::io::Error::from_raw_os_error(5)));
    }
}
