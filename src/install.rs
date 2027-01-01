//! 安装 / 卸载：把当前程序所在目录里的程序本体与预览组件整套复制到目标目录，
//! 注册文件关联并创建快捷方式。
//!
//! KakaView 内部预览组件随包一起复制，所以安装后可在程序内查看 PSD / PSB / PDF / 新版 AI：
//!   - PSD / PSB：解码器编译在程序里，无外部依赖
//!   - PDF / 新版 AI：`assets/pdfium.dll`
//!   - 老版 AI / EPS：按需下载的 Ghostscript 运行时（存于 `%LOCALAPPDATA%\\KakaView\\runtime\\gs`，
//!     若源目录自带 `assets/gs/` 也会一并复制并在更新时保留）
//!
//! 只复制程序本体与 `assets/` 目录，不会把开发目录里的其它东西带过去。

use std::path::{Path, PathBuf};

/// 相对程序目录的预览组件（缺失时安装报告里会提示，安装仍会继续）。
/// Ghostscript 属于按需下载组件，不列入必装清单。
pub const RUNTIME_COMPONENTS: &[(&str, &str)] = &[
    ("assets/pdfium.dll", "PDF / AI 预览（pdfium.dll）"),
    (
        "assets/kakaview_thumb.dll",
        "资源管理器缩略图（PSD / PSB / AI / PDF）",
    ),
];

/// 默认安装目录：当前用户的 `%LOCALAPPDATA%\Programs\KakaView`（不需要管理员权限）。
pub fn default_install_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(local) => PathBuf::from(local).join("Programs").join("KakaView"),
        None => std::env::temp_dir().join("KakaView"),
    }
}

pub struct InstallReport {
    pub target: PathBuf,
    pub installed_exe: PathBuf,
    pub copied_files: usize,
    pub missing: Vec<String>,
    pub association: Result<(), String>,
    pub shortcuts: Vec<PathBuf>,
    /// 本来就装在该目录（直接在安装目录里运行了 `--install`）
    pub already_installed: bool,
}

impl InstallReport {
    pub fn summary(&self) -> String {
        let mut s = String::new();
        if self.already_installed {
            s.push_str("程序已经安装在这个目录，不需要重复复制。\n\n");
        } else {
            s.push_str(&format!(
                "已安装到：{}\n共复制 {} 个文件。\n\n",
                self.target.display(),
                self.copied_files
            ));
        }
        if self.missing.is_empty() {
            s.push_str("KakaView 内置预览组件已就绪；老版 AI / EPS 首次打开时可按需下载预览组件。\n");
        } else {
            s.push_str("缺少以下预览组件，对应格式无法预览：\n");
            for m in &self.missing {
                s.push_str(&format!("  · {m}\n"));
            }
        }
        match &self.association {
            Ok(()) => s.push_str("文件关联：已注册“打开方式”和右键菜单。\n"),
            Err(e) => s.push_str(&format!("文件关联注册失败：{e}\n")),
        }
        if self.shortcuts.is_empty() {
            s.push_str("快捷方式：未能创建（不影响使用）。\n");
        } else {
            s.push_str("快捷方式：已创建开始菜单与桌面快捷方式。\n");
        }
        s.push_str("\n如需选择格式或设为默认看图器：打开 KakaView → 右上角“…”→“文件关联与打开方式”。");
        s
    }
}

/// 解析 `--install [目录] [--silent]` 参数（`args` 为不含 exe 路径的命令行参数列表）。
/// 返回 `Ok(None)` 表示未出现 `--install`；`Ok(Some((target_dir, silent)))` 表示解析成功，
/// 其中 `target_dir` 为 `None` 代表默认安装目录。
pub fn resolve_install_target(
    args: &[String],
) -> Result<Option<(Option<PathBuf>, bool)>, String> {
    let Some(pos) = args.iter().position(|a| a == "--install") else {
        return Ok(None);
    };
    let mut target: Option<PathBuf> = None;
    let mut silent = false;
    let mut i = pos + 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--silent" {
            silent = true;
            i += 1;
            continue;
        }
        if arg.starts_with("--") {
            return Err(format!("无法识别的安装参数：{arg}"));
        }
        if target.is_none() {
            if arg.trim().is_empty() {
                return Err("安装目录不能为空".into());
            }
            let dir = PathBuf::from(arg.trim_matches('"'));
            validate_install_dir(&dir)?;
            target = Some(dir);
        } else {
            return Err(format!("安装目录参数重复或多余：{arg}"));
        }
        i += 1;
    }
    Ok(Some((target, silent)))
}

/// 校验安装目标目录：拒绝磁盘根目录、Windows 系统目录（及其子目录）。
pub fn validate_install_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("安装目录不能为空".into());
    }
    let s = dir.to_string_lossy();
    if s.starts_with("--") {
        return Err(format!("非法的安装目录参数：{s}"));
    }
    let abs = std::path::absolute(dir).map_err(|e| format!("安装目录路径无效：{e}"))?;
    let canonical = abs.canonicalize().unwrap_or_else(|_| abs.clone());
    if is_drive_root(&canonical) || is_drive_root(&abs) {
        return Err(format!("不能安装到磁盘根目录：{}", dir.display()));
    }
    if let Some(win_dir) = std::env::var_os("WINDIR").map(PathBuf::from) {
        let win_canon = win_dir.canonicalize().unwrap_or_else(|_| win_dir.clone());
        if canonical == win_canon
            || canonical.starts_with(&win_canon)
            || abs.starts_with(&win_dir)
        {
            return Err(format!("不能安装到 Windows 系统目录：{}", dir.display()));
        }
    }
    Ok(())
}

fn is_drive_root(p: &Path) -> bool {
    use std::path::Component;
    let comps: Vec<Component<'_>> = p.components().collect();
    matches!(comps.as_slice(), [Component::Prefix(_), Component::RootDir])
        || matches!(comps.as_slice(), [Component::RootDir])
}

/// 安装到 `target`（`None` = 默认目录）。
pub fn install(target: Option<&Path>) -> Result<InstallReport, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{e}"))?;
    let src_dir = exe.parent().ok_or("无法定位程序所在目录")?.to_path_buf();
    let target_dir = target
        .map(Path::to_path_buf)
        .unwrap_or_else(default_install_dir);
    validate_install_dir(&target_dir)?;
    let exe_name = exe.file_name().ok_or("无法取得程序文件名")?.to_os_string();
    let installed_exe = target_dir.join(&exe_name);

    // 预览组件预检（只报告，不阻止安装）
    let mut missing = Vec::new();
    for (rel, label) in RUNTIME_COMPONENTS {
        if !src_dir.join(rel).is_file() {
            missing.push(format!("{label}（缺少 {rel}）"));
        }
    }

    let already_installed = same_dir(&src_dir, &target_dir);
    let mut copied_files = 0usize;
    if !already_installed {
        std::fs::create_dir_all(&target_dir)
            .map_err(|e| format!("无法创建安装目录 {}：{e}", target_dir.display()))?;
        copy_file(&exe, &installed_exe)?;
        copied_files += 1;
        let src_assets = src_dir.join("assets");
        if src_assets.is_dir() {
            copied_files += copy_dir(&src_assets, &target_dir.join("assets"))?;
        }
        let src_licenses = src_dir.join("licenses");
        if src_licenses.is_dir() {
            copied_files += copy_dir(&src_licenses, &target_dir.join("licenses"))?;
        }
        for doc in [
            "使用说明.txt",
            "README.txt",
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            "install-KakaView.bat",
        ] {
            let s = src_dir.join(doc);
            if s.is_file() {
                copy_file(&s, &target_dir.join(doc))?;
                copied_files += 1;
            }
        }
        // 复制完再核对一遍目标目录里的组件
        missing.clear();
        for (rel, label) in RUNTIME_COMPONENTS {
            if !target_dir.join(rel).is_file() {
                missing.push(format!("{label}（缺少 {rel}）"));
            }
        }
    }

    // 无论是否原地重装，都确保安装目录里有可双击的卸载入口
    let uninstall_bat = target_dir.join("uninstall-KakaView.bat");
    write_uninstall_bat(&uninstall_bat)?;

    // 关联注册交给安装后的程序自己执行（它才知道自己的路径）；
    // 已安装过的原地更新只刷新已存在的右键「打开方式」路径与「本软件内」候选，不重置右键勾选与一级菜单。
    let association = if already_installed {
        crate::assoc::refresh_registered_open_with_paths()
            .and_then(|()| {
                crate::assoc::register_default_candidates_for_cfg(
                    &crate::config::AppConfig::load(),
                )
            })
    } else {
        run_register(&installed_exe)
    };
    register_uninstall_entry(&installed_exe)?;
    let shortcuts = create_shortcuts(&installed_exe);

    Ok(InstallReport {
        target: target_dir,
        installed_exe,
        copied_files,
        missing,
        association,
        shortcuts,
        already_installed,
    })
}

fn write_uninstall_bat(path: &Path) -> Result<(), String> {
    std::fs::write(
        path,
        b"@echo off\r\nstart \"\" \"%~dp0kakaview.exe\" --uninstall\r\n",
    )
    .map_err(|e| format!("无法写入卸载脚本 {}：{e}", path.display()))
}

const UNINSTALL_REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\KakaView";

fn register_uninstall_entry(exe: &Path) -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(UNINSTALL_REG_KEY)
        .map_err(|e| format!("写入系统卸载项失败：{e}"))?;
    let exe_str = exe.to_string_lossy().to_string();
    let install_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let icon = format!("\"{exe_str}\",0");
    let uninstall_cmd = format!("\"{exe_str}\" --uninstall");
    key.set_value("DisplayName", &"KakaView")
        .map_err(|e| e.to_string())?;
    key.set_value("DisplayVersion", &env!("CARGO_PKG_VERSION"))
        .map_err(|e| e.to_string())?;
    key.set_value("Publisher", &"KK Studio")
        .map_err(|e| e.to_string())?;
    key.set_value("InstallLocation", &install_dir)
        .map_err(|e| e.to_string())?;
    key.set_value("DisplayIcon", &icon)
        .map_err(|e| e.to_string())?;
    key.set_value("UninstallString", &uninstall_cmd)
        .map_err(|e| e.to_string())?;
    key.set_value("NoModify", &1u32).map_err(|e| e.to_string())?;
    key.set_value("NoRepair", &1u32).map_err(|e| e.to_string())?;
    Ok(())
}

fn unregister_uninstall_entry() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.delete_subkey_all(UNINSTALL_REG_KEY) {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || matches!(e.raw_os_error(), Some(2 | 3 | 1018)) =>
        {
            Ok(())
        }
        Err(e) => Err(format!("删除系统卸载项失败：{e}")),
    }
}

/// 卸载：清除文件关联与快捷方式，只删除本程序释放的文件；目录内若有其他文件一律保留。
pub fn uninstall() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径：{e}"))?;
    let dir = exe.parent().ok_or("无法定位程序所在目录")?.to_path_buf();
    let assoc = crate::assoc::unregister_all_association();
    let unreg_entry = unregister_uninstall_entry();
    remove_shortcuts();

    if !looks_like_safe_install_dir(&dir, &exe) {
        let extra = match unreg_entry {
            Ok(()) => String::new(),
            Err(e) => format!("\n{e}"),
        };
        return Ok(format!(
            "已清除文件关联与快捷方式。当前目录不是安全的安装目录（可能是系统目录、桌面、源码目录或非 KakaView 安装目录），未删除任何文件。{extra}"
        ));
    }

    // 1. 只删除已知的应用文件清单，绝不碰用户放进安装目录的其它文件
    let exe_name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "kakaview.exe".into());
    let mut root_files: Vec<String> = [
        "kakaview.exe",
        "kakaview.exe.old",
        "uninstall-KakaView.bat",
        "install-KakaView.bat",
        "使用说明.txt",
        "README.txt",
        "LICENSE",
        "THIRD_PARTY_NOTICES.md",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if !root_files.contains(&exe_name) {
        root_files.push(exe_name.clone());
    }
    let mut locked_or_leftover = Vec::new();
    for name in &root_files {
        let p = dir.join(name);
        if p.is_file() && std::fs::remove_file(&p).is_err() {
            locked_or_leftover.push(p);
        }
    }

    // 2. assets：只清理本程序放入的已知文件/子目录（pdfium、Ghostscript 等），绝不强删整个 assets
    let mut retry_files: Vec<PathBuf> = locked_or_leftover.clone();
    let mut assets_delayed_dirs: Vec<PathBuf> = Vec::new();
    let assets_dir = dir.join("assets");
    if assets_dir.is_dir() {
        for f in [
            "pdfium.dll",
            "pdfium.dll.old",
            "kakaview_thumb.dll",
            "kakaview_thumb.dll.old",
            "LICENSE-PDFium.txt",
            "sample-coast.jpg",
            "sample-evening.jpg",
            "sample-mist.jpg",
            "sample-bamboo.jpg",
            "samples.json",
        ] {
            let p = assets_dir.join(f);
            if p.is_file() {
                if std::fs::remove_file(&p).is_err() {
                    retry_files.push(p);
                }
            }
        }
        remove_owned_tree_files(&assets_dir.join("gs"));
        for sub in ["gs", "fonts", "icons"] {
            let sub_dir = assets_dir.join(sub);
            // 只删除空子目录，陌生文件原样保留
            let _ = std::fs::remove_dir(&sub_dir);
            if sub_dir.is_dir() {
                assets_delayed_dirs.push(sub_dir);
            }
        }
        if let Ok(rd) = std::fs::read_dir(&assets_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("old"))
                    && std::fs::remove_file(&p).is_err()
                {
                    retry_files.push(p);
                }
            }
        }
        let _ = std::fs::remove_dir(&assets_dir);
    }

    if !crate::config::is_isolated_mode()
        && let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    {
        let runtime_root = local.join("KakaView").join("runtime");
        let gs_dir = runtime_root.join("gs");
        if gs_dir.is_dir() {
            remove_owned_tree_files(&gs_dir);
            let _ = std::fs::remove_dir(&gs_dir);
            let _ = std::fs::remove_dir(&runtime_root);
        }
    }

    let licenses_dir = dir.join("licenses");
    if licenses_dir.is_dir() {
        remove_owned_tree_files(&licenses_dir);
        let _ = std::fs::remove_dir(&licenses_dir);
    }
    if assets_dir.is_dir() {
        assets_delayed_dirs.push(assets_dir.clone());
    }

    // 扫描安装根目录残留的 .old 备份文件，纳入后台延迟重试清理
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("old"))
                && !retry_files.contains(&p)
                && std::fs::remove_file(&p).is_err()
            {
                retry_files.push(p);
            }
        }
    }

    let dir_str = dir.to_string_lossy().to_string();
    if dir_str.contains('"') {
        return Err("安装目录路径包含非法字符，请手动删除剩余程序文件。".into());
    }
    // 正在运行的 exe / pdfium.dll 被系统锁定，交给后台 cmd 循环重试删除清单内文件，
    // 并用不带 /s 的 rmdir 只删除“已空”的目录（绝不递归强删，剩余陌生文件会保留下来）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let exe_quoted = format!("\"{}\"", dir.join(&exe_name).to_string_lossy());
        let mut del_cmds = String::new();
        for extra in &retry_files {
            let s = extra.to_string_lossy().replace('"', "");
            del_cmds.push_str(&format!("del /f /q \"{s}\" 2>nul & "));
        }
        for sub in &assets_delayed_dirs {
            del_cmds.push_str(&format!(
                "rmdir \"{}\" 2>nul & ",
                sub.to_string_lossy().replace('"', "")
            ));
        }
        del_cmds.push_str(&format!(
            "rmdir \"{}\" 2>nul & ",
            licenses_dir.to_string_lossy().replace('"', "")
        ));
        let _ = std::process::Command::new("cmd")
            .raw_arg(format!(
                "/C for /L %i in (1,1,30) do @(del /f /q {exe_quoted} 2>nul & {del_cmds}rmdir \"{dir_str}\" 2>nul & if not exist \"{dir_str}\" exit /b) & ping -n 2 127.0.0.1 >nul"
            ))
            .creation_flags_no_window()
            .spawn();
    }
    #[cfg(not(windows))]
    drop((retry_files, assets_delayed_dirs));
    let tail_note = if dir.exists() {
        "若目录内还有你自己放入的其它文件，目录会被保留，请自行检查后清理。"
    } else {
        ""
    };
    let mut issues: Vec<String> = Vec::new();
    if let Err(e) = assoc {
        issues.push(format!("清除文件关联时出错：{e}"));
    }
    if let Err(e) = unreg_entry {
        issues.push(e);
    }
    if issues.is_empty() {
        Ok(format!("已卸载，程序文件与空目录将在几秒内清理：{dir_str}。{tail_note}"))
    } else {
        Ok(format!(
            "已删除程序文件，但{}\n程序文件与空目录将在几秒内清理：{dir_str}。{tail_note}",
            issues.join("；")
        ))
    }
}

fn remove_owned_tree_files(root: &Path) {
    if !root.is_dir() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            remove_owned_tree_files(&p);
            let _ = std::fs::remove_dir(&p);
        } else if p.is_file() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn looks_like_safe_install_dir(dir: &Path, exe: &Path) -> bool {
    if validate_install_dir(dir).is_err() {
        return false;
    }
    if is_drive_root(dir) || dir.parent().is_none() {
        return false;
    }
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    // 源码目录或 Git 工作区绝不清理
    if canonical.join("Cargo.toml").exists() || canonical.join(".git").exists() {
        return false;
    }
    // 桌面绝不整体清理
    if let Some(desktop) = desktop_dir() {
        let dc = desktop.canonicalize().unwrap_or(desktop);
        if canonical == dc {
            return false;
        }
    }
    // 必须确实像 KakaView 安装目录：存在主程序本体，且存在 assets 目录或卸载脚本之一
    let has_exe = canonical.join("kakaview.exe").is_file()
        || canonical.join(exe.file_name().unwrap_or_default()).is_file();
    let has_marker = canonical.join("assets").is_dir()
        || canonical.join("uninstall-KakaView.bat").is_file()
        || canonical.join("install-KakaView.bat").is_file();
    has_exe && has_marker
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建目录 {}：{e}", parent.display()))?;
    }
    match std::fs::copy(src, dst) {
        Ok(_) => Ok(()),
        Err(first) => {
            // 目标文件可能正在运行（已装过且正在用）：先改名让出位置，再复制
            let name = dst
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let old = dst.with_file_name(format!("{name}.old"));
            let _ = std::fs::remove_file(&old);
            if std::fs::rename(dst, &old).is_err() {
                return Err(format!(
                    "无法复制 {} → {}：{first}（目标可能正在运行，请先关闭 KakaView）",
                    src.display(),
                    dst.display()
                ));
            }
            if let Err(e) = std::fs::copy(src, dst) {
                let rollback = std::fs::rename(&old, dst);
                if let Err(rb) = rollback {
                    return Err(format!(
                        "无法复制 {} → {}：{e}；恢复原文件也失败（原文件保留在 {}）：{rb}",
                        src.display(),
                        dst.display(),
                        old.display()
                    ));
                }
                return Err(format!("无法复制 {} → {}：{e}", src.display(), dst.display()));
            }
            let _ = std::fs::remove_file(&old);
            Ok(())
        }
    }
}

fn copy_dir(src: &Path, dst: &Path) -> Result<usize, String> {
    let mut n = 0usize;
    std::fs::create_dir_all(dst).map_err(|e| format!("无法创建目录 {}：{e}", dst.display()))?;
    let rd = std::fs::read_dir(src).map_err(|e| format!("无法读取目录 {}：{e}", src.display()))?;
    for entry in rd.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        if name == "old" || name.to_string_lossy().ends_with(".old") {
            continue;
        }
        let target = dst.join(&name);
        if p.is_dir() {
            n += copy_dir(&p, &target)?;
        } else if p.is_file() {
            copy_file(&p, &target)?;
            n += 1;
        }
    }
    Ok(n)
}

fn run_register(exe: &Path) -> Result<(), String> {
    let status = std::process::Command::new(exe)
        .arg("--register-default")
        .creation_flags_no_window()
        .status()
        .map_err(|e| format!("无法启动安装后的程序：{e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("安装后的程序注册文件关联时返回了错误".into())
    }
}

/// 读取当前用户真实桌面目录（支持 OneDrive 重定向的桌面），失败回退 `%USERPROFILE%\Desktop`。
fn desktop_dir() -> Option<PathBuf> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let key_path = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";
    if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(key_path) {
        if let Ok(raw) = key.get_value::<String, _>("Desktop") {
            if !raw.trim().is_empty() {
                return Some(PathBuf::from(expand_env_vars(&raw)));
            }
        }
    }
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop"))
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let var_name = &after[..end];
        match std::env::var(var_name) {
            Ok(val) => out.push_str(&val),
            Err(_) => {
                out.push('%');
                out.push_str(var_name);
                out.push('%');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn start_menu_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|appdata| {
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
    })
}

fn uninstall_shortcut_path() -> Option<PathBuf> {
    Some(start_menu_dir()?.join("卸载 KakaView.lnk"))
}

fn shortcut_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = start_menu_dir() {
        out.push(dir.join("KakaView.lnk"));
    }
    if let Some(desktop) = desktop_dir() {
        out.push(desktop.join("KakaView.lnk"));
    }
    out
}

fn create_shortcuts(exe: &Path) -> Vec<PathBuf> {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let mut made = Vec::new();
    for p in shortcut_paths() {
        if !p.parent().is_some_and(|d| d.is_dir()) {
            continue;
        }
        if create_shortcut(&p, exe, dir, None) && p.is_file() {
            made.push(p);
        }
    }
    if let Some(p) = uninstall_shortcut_path()
        && p.parent().is_some_and(|d| d.is_dir())
        && create_shortcut(&p, exe, dir, Some("--uninstall"))
        && p.is_file()
    {
        made.push(p);
    }
    made
}

/// 用 Shell Link COM 接口直接写 .lnk（不依赖 PowerShell）。
#[cfg(windows)]
fn create_shortcut(lnk: &Path, target: &Path, work_dir: &Path, args: Option<&str>) -> bool {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{IUnknown, Interface, PCWSTR};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        // 已经在其它模式初始化过也没关系（返回 RPC_E_CHANGED_MODE），继续用即可
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let uninit = init.is_ok();
        let ok = (|| -> bool {
            let link: IShellLinkW = match CoCreateInstance::<Option<&IUnknown>, IShellLinkW>(
                &ShellLink,
                None,
                CLSCTX_INPROC_SERVER,
            ) {
                Ok(l) => l,
                Err(_) => return false,
            };
            let target_w = wide(&target.to_string_lossy());
            let dir_w = wide(&work_dir.to_string_lossy());
            let lnk_w = wide(&lnk.to_string_lossy());
            if link.SetPath(PCWSTR(target_w.as_ptr())).is_err() {
                return false;
            }
            let _ = link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr()));
            if let Some(a) = args {
                let args_w = wide(a);
                let _ = link.SetArguments(PCWSTR(args_w.as_ptr()));
            }
            let Ok(file) = link.cast::<IPersistFile>() else {
                return false;
            };
            file.Save(PCWSTR(lnk_w.as_ptr()), true).is_ok()
        })();
        if uninit {
            CoUninitialize();
        }
        ok
    }
}

#[cfg(not(windows))]
fn create_shortcut(_lnk: &Path, _target: &Path, _work_dir: &Path, _args: Option<&str>) -> bool {
    false
}

fn remove_shortcuts() {
    for p in shortcut_paths() {
        let _ = std::fs::remove_file(p);
    }
    if let Some(p) = uninstall_shortcut_path() {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(windows)]
trait NoWindowCmd {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}

#[cfg(windows)]
impl NoWindowCmd for std::process::Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(0x08000000)
    }
}

#[cfg(not(windows))]
trait NoWindowCmd {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}

#[cfg(not(windows))]
impl NoWindowCmd for std::process::Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn ghostscript_is_optional_and_not_a_required_component() {
        assert!(RUNTIME_COMPONENTS.iter().all(|(rel, _)| !rel.starts_with("assets/gs")));
        assert!(RUNTIME_COMPONENTS.iter().any(|(rel, _)| *rel == "assets/pdfium.dll"));
        assert!(RUNTIME_COMPONENTS.iter().any(|(rel, _)| *rel == "assets/kakaview_thumb.dll"));
        let report = InstallReport {
            target: PathBuf::from(r"C:\Apps\KakaView"),
            installed_exe: PathBuf::from(r"C:\Apps\KakaView\kakaview.exe"),
            copied_files: 3,
            missing: Vec::new(),
            association: Ok(()),
            shortcuts: Vec::new(),
            already_installed: false,
        };
        assert!(!report.summary().contains("缺少以下预览组件"));
    }

    #[test]
    fn resolve_install_target_cases() {
        assert_eq!(
            resolve_install_target(&s(&["--install", "--silent"])).unwrap(),
            Some((None, true))
        );
        assert_eq!(
            resolve_install_target(&s(&["--install"])).unwrap(),
            Some((None, false))
        );
        assert_eq!(
            resolve_install_target(&s(&["--install", r"D:\Apps\KV", "--silent"])).unwrap(),
            Some((Some(PathBuf::from(r"D:\Apps\KV")), true))
        );
        assert_eq!(
            resolve_install_target(&s(&["foo.png", "--isolated"])).unwrap(),
            None
        );
    }

    #[test]
    fn resolve_install_target_rejects_dangerous_or_bad_args() {
        assert!(resolve_install_target(&s(&["--install", r"C:\", "--silent"])).is_err());
        assert!(resolve_install_target(&s(&["--install", ""])).is_err());
        assert!(resolve_install_target(&s(&["--install", "--unknown-flag"])).is_err());
        if let Some(win) = std::env::var_os("WINDIR") {
            let w = win.to_string_lossy().to_string();
            assert!(resolve_install_target(&s(&["--install", &w])).is_err());
        }
    }

    #[test]
    fn safe_uninstall_dir_rejects_root_and_source_dirs() {
        let exe = PathBuf::from(r"C:\Tools\KakaView\kakaview.exe");
        assert!(!looks_like_safe_install_dir(Path::new(r"C:\"), &exe));
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert!(!looks_like_safe_install_dir(&src, &exe));
    }

    #[test]
    fn uninstall_bat_is_ascii_and_invokes_uninstall_flag() {
        let dir = std::env::temp_dir().join(format!("kakaview-bat-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bat = dir.join("uninstall-KakaView.bat");
        write_uninstall_bat(&bat).unwrap();
        let bytes = std::fs::read(&bat).unwrap();
        assert!(bytes.is_ascii());
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(
            text,
            "@echo off\r\nstart \"\" \"%~dp0kakaview.exe\" --uninstall\r\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_file_rolls_back_old_when_copy_fails() {
        let dir = std::env::temp_dir().join(format!(
            "kakaview-copy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("kakaview.exe");
        std::fs::write(&dst, b"old-binary").unwrap();
        // src 指向不存在的文件；第一次 copy 失败后走 .old 分支，第二次 copy 也失败，应回滚 old 到 dst
        let missing_src = dir.join("does-not-exist-src.exe");
        assert!(copy_file(&missing_src, &dst).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"old-binary");
        assert!(!dir.join("kakaview.exe.old").exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
