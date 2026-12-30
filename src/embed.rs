//! 将 .ico、版本信息与 PerMonitorV2 DPI manifest 直接写入 PE 可执行文件。
//! 不依赖外部 rc.exe / mt.exe，使用 Win32 UpdateResourceW 原生接口。

use std::path::Path;

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[cfg(windows)]
fn int_res(id: u16) -> windows::core::PCWSTR {
    windows::core::PCWSTR(id as usize as *const u16)
}

#[cfg(windows)]
pub fn embed_into_exe(
    exe_path: &Path,
    ico_bytes: &[u8],
    extra_icons: &[(u16, Vec<u8>)],
) -> Result<(), String> {
    use windows::Win32::System::LibraryLoader::{
        BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW,
    };

    let entries = parse_ico(ico_bytes)?;
    if entries.is_empty() {
        return Err("ICO 文件为空".into());
    }

    let wide_exe: Vec<u16> = exe_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hupd = BeginUpdateResourceW(windows::core::PCWSTR(wide_exe.as_ptr()), false)
            .map_err(|e| format!("无法打开可执行文件资源：{e}"))?;
        let mut group_entries: Vec<u8> = Vec::with_capacity(6 + entries.len() * 14);
        group_entries.extend_from_slice(&0u16.to_le_bytes()); // reserved
        group_entries.extend_from_slice(&1u16.to_le_bytes()); // type = icon
        group_entries.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (idx, e) in entries.iter().enumerate() {
            let id = (idx + 1) as u16;
            UpdateResourceW(
                hupd,
                int_res(3), // RT_ICON = 3（注意 1 是 RT_CURSOR，RT_GROUP_ICON = RT_ICON + 11 = 14）
                int_res(id),
                0, // LANG_NEUTRAL
                Some(e.data.as_ptr() as *const std::ffi::c_void),
                e.data.len() as u32,
            )
            .map_err(|err| format!("写入图标资源失败：{err}"))?;

            // GRPICONDIRENTRY 严格 14 字节：宽、高、颜色数、保留各 1 字节（256 记为 0），随后 WORD 字段
            group_entries.push(e.width.min(256) as u8);
            group_entries.push(e.height.min(256) as u8);
            group_entries.extend_from_slice(&[0u8, 0u8]); // bColorCount, bReserved
            group_entries
                .extend_from_slice(&(if e.planes == 0 { 1u16 } else { e.planes }).to_le_bytes());
            group_entries.extend_from_slice(&e.bit_count.to_le_bytes());
            group_entries.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            group_entries.extend_from_slice(&id.to_le_bytes());
        }

        // 额外格式图标（独立 group id，供 ProgID DefaultIcon 用 "{exe},-ID" 引用）
        for (gid, extra_ico) in extra_icons {
            let entries_e = parse_ico(extra_ico)?;
            let mut grp: Vec<u8> = Vec::with_capacity(6 + entries_e.len() * 14);
            grp.extend_from_slice(&0u16.to_le_bytes());
            grp.extend_from_slice(&1u16.to_le_bytes());
            grp.extend_from_slice(&(entries_e.len() as u16).to_le_bytes());
            for (idx, e) in entries_e.iter().enumerate() {
                let rid = (1000 + (*gid as usize) * 32 + idx) as u16;
                UpdateResourceW(
                    hupd,
                    int_res(3), // RT_ICON = 3
                    int_res(rid),
                    0, // LANG_NEUTRAL
                    Some(e.data.as_ptr() as *const std::ffi::c_void),
                    e.data.len() as u32,
                )
                .map_err(|err| format!("写入格式图标资源失败：{err}"))?;
                grp.push(e.width.min(256) as u8);
                grp.push(e.height.min(256) as u8);
                grp.extend_from_slice(&[0u8, 0u8]);
                grp.extend_from_slice(&(if e.planes == 0 { 1u16 } else { e.planes }).to_le_bytes());
                grp.extend_from_slice(&e.bit_count.to_le_bytes());
                grp.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
                grp.extend_from_slice(&rid.to_le_bytes());
            }
            UpdateResourceW(
                hupd,
                int_res(14),
                int_res(*gid),
                0, // LANG_NEUTRAL
                Some(grp.as_ptr() as *const std::ffi::c_void),
                grp.len() as u32,
            )
            .map_err(|e| format!("写入格式图标组失败：{e}"))?;
        }

        UpdateResourceW(
            hupd,
            int_res(14), // RT_GROUP_ICON
            int_res(1),
            0,
            Some(group_entries.as_ptr() as *const std::ffi::c_void),
            group_entries.len() as u32,
        )
        .map_err(|e| format!("写入图标组资源失败：{e}"))?;

        let ver = build_version_resource();
        UpdateResourceW(
            hupd,
            int_res(16), // RT_VERSION
            int_res(1),
            0,
            Some(ver.as_ptr() as *const std::ffi::c_void),
            ver.len() as u32,
        )
        .map_err(|e| format!("写入版本信息失败：{e}"))?;

        let manifest = dpi_manifest();
        UpdateResourceW(
            hupd,
            int_res(24), // RT_MANIFEST
            int_res(1),
            0,
            Some(manifest.as_ptr() as *const std::ffi::c_void),
            manifest.len() as u32,
        )
        .map_err(|e| format!("写入 DPI 清单失败：{e}"))?;

        EndUpdateResourceW(hupd, false).map_err(|e| format!("提交可执行文件资源失败：{e}"))?;
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn embed_into_exe(
    _exe_path: &Path,
    _ico_bytes: &[u8],
    _extra: &[(u16, Vec<u8>)],
) -> Result<(), String> {
    Ok(())
}
pub fn dpi_manifest() -> Vec<u8> {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n\
<assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\">\r\n\
  <assemblyIdentity version=\"{ver}\" processorArchitecture=\"*\" name=\"KK.KakaView\" type=\"win32\"/>\r\n\
  <description>KakaView</description>\r\n\
  <trustInfo xmlns=\"urn:schemas-microsoft-com:asm.v2\">\r\n\
    <security><requestedPrivileges xmlns=\"urn:schemas-microsoft-com:asm.v3\">\
      <requestedExecutionLevel level=\"asInvoker\" uiAccess=\"false\"/>\r\n\
    </requestedPrivileges></security>\r\n\
  </trustInfo>\r\n\
  <application xmlns=\"urn:schemas-microsoft-com:asm.v3\"><windowsSettings>\r\n\
    <dpiAwareness xmlns=\"http://schemas.microsoft.com/SMI/2016/WindowsSettings\">PerMonitorV2</dpiAwareness>\r\n\
    <dpiAware xmlns=\"http://schemas.microsoft.com/SMI/2005/WindowsSettings\">true/pm</dpiAware>\r\n\
    <longPathAware xmlns=\"http://schemas.microsoft.com/SMI/2016/WindowsSettings\">true</longPathAware>\r\n\
  </windowsSettings></application>\r\n\
</assembly>\r\n",
        ver = version_quad()
    )
    .into_bytes()
}

fn version_parts() -> [u16; 4] {
    let mut out = [0u16; 4];
    for (i, seg) in env!("CARGO_PKG_VERSION").split('.').take(4).enumerate() {
        let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
        out[i] = digits.parse::<u16>().unwrap_or(0);
    }
    out
}

fn version_quad() -> String {
    let [a, b, c, d] = version_parts();
    format!("{a}.{b}.{c}.{d}")
}
/// 若目标 exe 正在运行无法直接写资源，则复制自身到临时目录，由临时副本完成写入并自删除。
#[cfg(windows)]
fn collect_extra_icons(target_exe: &Path) -> Vec<(u16, Vec<u8>)> {
    let list: &[(u16, &str)] = &[
        (2, "img.ico"),
        (3, "png.ico"),
        (4, "gif.ico"),
        (5, "psd.ico"),
        (6, "pdf.ico"),
        (7, "ai.ico"),
        (8, "eps.ico"),
        (9, "psb.ico"),
        (10, "svg.ico"),
    ];
    let mut out = Vec::new();
    let dir = target_exe.parent().unwrap_or_else(|| Path::new("."));
    for (gid, name) in list {
        let candidates = [
            dir.join("icons").join(name),
            dir.join("assets").join("icons").join(name),
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join("icons")
                .join(name),
        ];
        for c in candidates {
            if let Ok(b) = std::fs::read(&c) {
                out.push((*gid, b));
                break;
            }
        }
    }
    out
}
pub fn post_build_embed(target_exe: &Path, ico_path: &Path) -> Result<(), String> {
    let ico = std::fs::read(ico_path).map_err(|e| format!("读取 ICO 失败：{e}"))?;
    let extra = collect_extra_icons(target_exe);
    let extra_dir = std::env::temp_dir().join(format!("kakaview-extra-ico-{}", std::process::id()));
    match embed_into_exe(target_exe, &ico, &extra) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            let _ = std::fs::create_dir_all(&extra_dir);
            for (gid, b) in &extra {
                let _ = std::fs::write(extra_dir.join(format!("{gid}.ico")), b);
            }
            let temp_copy =
                std::env::temp_dir().join(format!("kakaview-embed-{}.exe", std::process::id()));
            std::fs::copy(
                std::env::current_exe().map_err(|e| e.to_string())?,
                &temp_copy,
            )
            .map_err(|e| format!("创建资源写入副本失败：{e}（原始错误：{first_err}）"))?;
            let status = std::process::Command::new(&temp_copy)
                .arg("--embed-worker")
                .arg(target_exe)
                .arg(ico_path)
                .arg(&extra_dir)
                .status();
            let _ = std::fs::remove_file(&temp_copy);
            let _ = std::fs::remove_dir_all(&extra_dir);
            match status {
                Ok(s) if s.success() => Ok(()),
                _ => Err(format!("资源写入子进程失败（原始错误：{first_err}）")),
            }
        }
    }
}
pub fn embed_worker(target_exe: &Path, ico_path: &Path, extra_dir: &Path) -> i32 {
    std::thread::sleep(std::time::Duration::from_millis(350));
    let Ok(ico) = std::fs::read(ico_path) else {
        return 2;
    };
    let mut extra: Vec<(u16, Vec<u8>)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(extra_dir) {
        for e in rd.flatten() {
            if let Some(stem) = e
                .path()
                .file_stem()
                .and_then(|s| s.to_string_lossy().parse::<u16>().ok())
            {
                if let Ok(b) = std::fs::read(e.path()) {
                    extra.push((stem, b));
                }
            }
        }
    }
    for attempt in 0..10 {
        match embed_into_exe(target_exe, &ico, &extra) {
            Ok(()) => return 0,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1))),
        }
    }
    1
}
struct IconEntry {
    width: u16,
    height: u16,
    planes: u16,
    bit_count: u16,
    data: Vec<u8>,
}
fn parse_ico(bytes: &[u8]) -> Result<Vec<IconEntry>, String> {
    if bytes.len() < 6
        || u16::from_le_bytes([bytes[0], bytes[1]]) != 0
        || u16::from_le_bytes([bytes[2], bytes[3]]) != 1
    {
        return Err("不是有效的 ICO 文件".into());
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let mut out = Vec::new();
    for i in 0..count {
        let off = 6 + i * 16;
        if off + 16 > bytes.len() {
            break;
        }
        let w = if bytes[off] == 0 {
            256u16
        } else {
            bytes[off] as u16
        };
        let h = if bytes[off + 1] == 0 {
            256u16
        } else {
            bytes[off + 1] as u16
        };
        let planes = u16::from_le_bytes([bytes[off + 4], bytes[off + 5]]);
        let bc = u16::from_le_bytes([bytes[off + 6], bytes[off + 7]]);
        let sz = u32::from_le_bytes([
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]) as usize;
        let pos = u32::from_le_bytes([
            bytes[off + 12],
            bytes[off + 13],
            bytes[off + 14],
            bytes[off + 15],
        ]) as usize;
        if pos + sz <= bytes.len() {
            out.push(IconEntry {
                width: w,
                height: h,
                planes,
                bit_count: bc,
                data: bytes[pos..pos + sz].to_vec(),
            });
        }
    }
    Ok(out)
}
fn build_version_resource() -> Vec<u8> {
    fn u16z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn block_align(v: &mut Vec<u8>) {
        while v.len() % 4 != 0 {
            v.push(0);
        }
    }
    fn write_u16(v: &mut Vec<u8>, n: u16) {
        v.extend_from_slice(&n.to_le_bytes());
    }
    fn write_u32(v: &mut Vec<u8>, n: u32) {
        v.extend_from_slice(&n.to_le_bytes());
    }
    fn str_info(key: &str, val: &str) -> Vec<u8> {
        let mut b = Vec::new();
        write_u16(&mut b, 0);
        write_u16(&mut b, ((val.encode_utf16().count() + 1) * 2) as u16);
        write_u16(&mut b, 1);
        for w in u16z(key) {
            write_u16(&mut b, w);
        }
        block_align(&mut b);
        for w in u16z(val) {
            write_u16(&mut b, w);
        }
        block_align(&mut b);
        let len = b.len() as u16;
        b[0..2].copy_from_slice(&len.to_le_bytes());
        b
    }
    let ver_str = version_quad();
    let [v0, v1, v2, v3] = version_parts();
    let ver_ms = (u32::from(v0) << 16) | u32::from(v1);
    let ver_ls = (u32::from(v2) << 16) | u32::from(v3);
    let mut table = Vec::new();
    let pairs = [
        ("CompanyName", "KK Studio"),
        ("FileDescription", "KakaView - 轻量看图与设计文件查看器"),
        ("FileVersion", ver_str.as_str()),
        ("InternalName", "kakaview"),
        ("OriginalFilename", "kakaview.exe"),
        ("ProductName", "KakaView"),
        ("ProductVersion", ver_str.as_str()),
    ];
    for (k, v) in pairs {
        block_align(&mut table);
        table.extend(str_info(k, v));
    }
    let mut st = Vec::new();
    write_u16(&mut st, 0);
    write_u16(&mut st, 0);
    write_u16(&mut st, 1);
    for w in u16z("080404B0") {
        write_u16(&mut st, w);
    }
    block_align(&mut st);
    st.extend(table);
    let st_len = st.len() as u16;
    st[0..2].copy_from_slice(&st_len.to_le_bytes());
    let mut sft = Vec::new();
    write_u16(&mut sft, 0);
    write_u16(&mut sft, 0);
    write_u16(&mut sft, 1);
    for w in u16z("StringFileInfo") {
        write_u16(&mut sft, w);
    }
    block_align(&mut sft);
    sft.extend(st);
    let sft_len = sft.len() as u16;
    sft[0..2].copy_from_slice(&sft_len.to_le_bytes());
    // VarFileInfo -> Translation
    let mut tr_data = Vec::new();
    write_u16(&mut tr_data, 0x0804);
    write_u16(&mut tr_data, 0x04B0);
    let mut tr_block = Vec::new();
    write_u16(&mut tr_block, 0);
    write_u16(&mut tr_block, tr_data.len() as u16);
    write_u16(&mut tr_block, 0);
    for w in u16z("Translation") {
        write_u16(&mut tr_block, w);
    }
    block_align(&mut tr_block);
    tr_block.extend(&tr_data);
    let tr_len = tr_block.len() as u16;
    tr_block[0..2].copy_from_slice(&tr_len.to_le_bytes());
    let mut vft = Vec::new();
    write_u16(&mut vft, 0);
    write_u16(&mut vft, 0);
    write_u16(&mut vft, 1);
    for w in u16z("VarFileInfo") {
        write_u16(&mut vft, w);
    }
    block_align(&mut vft);
    vft.extend(tr_block);
    let vft_len = vft.len() as u16;
    vft[0..2].copy_from_slice(&vft_len.to_le_bytes());
    let mut ffi = Vec::new();
    write_u32(&mut ffi, 0xFEEF04BD); // signature
    write_u32(&mut ffi, 0x00010000); // struct version
    write_u32(&mut ffi, ver_ms); // file version MS
    write_u32(&mut ffi, ver_ls); // file version LS
    write_u32(&mut ffi, ver_ms); // product version MS
    write_u32(&mut ffi, ver_ls); // product version LS
    write_u32(&mut ffi, 0x0000003F); // mask
    write_u32(&mut ffi, 0x00000000); // flags
    write_u32(&mut ffi, 0x00040004); // OS = NT, type = windows32
    write_u32(&mut ffi, 0x00000001); // VFT_APP
    write_u32(&mut ffi, 0);
    write_u32(&mut ffi, 0);
    write_u32(&mut ffi, 0);
    let mut root = Vec::new();
    write_u16(&mut root, 0);
    write_u16(&mut root, 52); // sizeof VS_FIXEDFILEINFO in bytes (0x34)
    write_u16(&mut root, 0);
    for w in u16z("VS_VERSION_INFO") {
        write_u16(&mut root, w);
    }
    block_align(&mut root);
    root.extend(&ffi);
    block_align(&mut root);
    root.extend(sft);
    block_align(&mut root);
    root.extend(vft);
    let root_len = root.len() as u16;
    root[0..2].copy_from_slice(&root_len.to_le_bytes());
    root
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_quad_matches_cargo_pkg_version() {
        let mut expected: Vec<u16> = env!("CARGO_PKG_VERSION")
            .split('.')
            .take(4)
            .map(|s| s.parse::<u16>().unwrap_or(0))
            .collect();
        while expected.len() < 4 {
            expected.push(0);
        }
        assert_eq!(
            super::version_quad(),
            format!("{}.{}.{}.{}", expected[0], expected[1], expected[2], expected[3])
        );
        let manifest = String::from_utf8(super::dpi_manifest()).unwrap();
        assert!(manifest.contains(&format!("version=\"{}\"", super::version_quad())));
        let res = super::build_version_resource();
        let needle: Vec<u8> = "FileVersion".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert!(res.windows(needle.len()).any(|w| w == needle.as_slice()));
    }
}
