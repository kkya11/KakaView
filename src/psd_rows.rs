use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use image::RgbaImage;

const MAX_IO_BAND_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RESOURCE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ICC_BYTES: u32 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
enum CompressionMode {
    Raw,
    Rle,
    Zip {
        offset: u64,
        length: u64,
        prediction: bool,
    },
}

/// 只读 PSD/PSB 合并图行偏移索引与局部解码器。
///
/// 打开时仅读取文件头、色彩数据、图像资源和行偏移/压缩流位置，不读取图层或合并图像素。
pub struct PsdRowReader {
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub depth: u16,
    pub color_mode: u16,
    pub icc_profile: Option<Vec<u8>>,
    pub dpi: Option<(u32, u32)>,
    file: File,
    mode: CompressionMode,
    row_bytes: usize,
    row_offsets: Vec<u64>,
    color_channels: u16,
    merged_alpha: bool,
    has_real_merged_data: bool,
    palette: Vec<u8>,
    read_buf: Vec<u8>,
    row_buf: Vec<u8>,
    zip_cursor: Option<ZipCursor>,
    #[cfg(test)]
    zip_inflated_bytes: usize,
}

/// 常驻 ZIP 合并图前向解压游标：仅持有压缩输入缓冲、解压块缓冲、当前行组装缓冲与解压器状态，
/// 不缓存整幅像素平面。后续请求行区间在当前行位置之后时直接断点续传，避免瓦片乱序反复从头解压。
struct ZipCursor {
    offset: u64,
    length: u64,
    prediction: bool,
    decomp: flate2::Decompress,
    input: Vec<u8>,
    in_base: u64,
    in_filled: usize,
    stream_read: u64,
    cur_plane: usize,
    cur_row: u32,
    cur_filled: usize,
    chunk_len: usize,
    chunk_pos: usize,
    chunk_buf: Vec<u8>,
}

impl PsdRowReader {
    /// 构建合并图行偏移索引；不支持的压缩方式、位深或色彩模式返回 `Err` 供调用方回退。
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| format!("无法打开 PSD 文件：{e}"))?;
        let file_size = file
            .metadata()
            .map_err(|e| format!("无法读取 PSD 文件大小：{e}"))?
            .len();

        let header =
            read_array::<26, _>(&mut file).map_err(|e| format!("读取 PSD 文件头失败：{e}"))?;
        if &header[..4] != b"8BPS" {
            return Err("PSD 签名无效".into());
        }
        let version = u16::from_be_bytes([header[4], header[5]]);
        let length_size = match version {
            1 => 4u64,
            2 => 8u64,
            v => return Err(format!("不支持的 PSD/PSB 版本：{v}")),
        };
        let channels = u16::from_be_bytes([header[12], header[13]]);
        let height = u32::from_be_bytes([header[14], header[15], header[16], header[17]]);
        let width = u32::from_be_bytes([header[18], header[19], header[20], header[21]]);
        let depth = u16::from_be_bytes([header[22], header[23]]);
        let color_mode = u16::from_be_bytes([header[24], header[25]]);

        let max_dimension = if version == 2 { 300_000 } else { 30_000 };
        if width == 0 || height == 0 || width > max_dimension || height > max_dimension {
            return Err(format!("PSD 尺寸超出范围：{width}x{height}"));
        }
        if !(1..=56).contains(&channels) {
            return Err(format!("PSD 通道数无效：{channels}"));
        }
        if !matches!(depth, 1 | 8 | 16) {
            return Err(format!(
                "不支持位深 {depth} 的行局部解码（支持 1/8/16 位，32 位浮点请回退）"
            ));
        }

        let color_channels = match color_mode {
            0 | 1 | 2 | 8 => 1u16,
            3 | 9 => 3u16,
            4 => 4u16,
            m => {
                return Err(format!(
                    "色彩模式 {m} 不支持按行局部转 RGBA（请回退完整解码）"
                ));
            }
        };
        if color_mode == 9 && depth == 16 {
            return Err("16-bit Lab 通道编码请回退完整解码".into());
        }
        if depth == 1 && color_mode != 0 {
            return Err("1-bit 位深仅支持 Bitmap 色彩模式".into());
        }
        if channels < color_channels {
            return Err(format!(
                "PSD 通道数 {channels} 少于色彩模式所需 {color_channels}"
            ));
        }

        let row_bytes_u64 = match depth {
            1 => u64::from(width).div_ceil(8),
            8 => u64::from(width),
            16 => u64::from(width) * 2,
            _ => unreachable!(),
        };
        let row_bytes =
            usize::try_from(row_bytes_u64).map_err(|_| "row_bytes 超出地址空间".to_string())?;

        let color_data_len = u64::from(u32::from_be_bytes(
            read_array::<4, _>(&mut file)
                .map_err(|e| format!("读取 Color Mode Data 长度失败：{e}"))?,
        ));
        let color_data_pos = file
            .stream_position()
            .map_err(|e| format!("定位 Color Mode Data 失败：{e}"))?;
        let color_data_end = color_data_pos
            .checked_add(color_data_len)
            .ok_or_else(|| "Color Mode Data 偏移溢出".to_string())?;
        if color_data_end > file_size {
            return Err("Color Mode Data 超出文件范围".into());
        }
        let mut palette = Vec::new();
        if color_mode == 2 {
            if color_data_len < 768 {
                return Err(format!("Indexed 调色板长度不足：{color_data_len}"));
            }
            palette = read_exact_vec(&mut file, 768)?;
        }
        file.seek(SeekFrom::Start(color_data_end))
            .map_err(|e| format!("跳过 Color Mode Data 失败：{e}"))?;

        let resources_len = u64::from(u32::from_be_bytes(
            read_array::<4, _>(&mut file)
                .map_err(|e| format!("读取 Image Resources 长度失败：{e}"))?,
        ));
        let resources_start = file
            .stream_position()
            .map_err(|e| format!("定位 Image Resources 失败：{e}"))?;
        let resources_end = resources_start
            .checked_add(resources_len)
            .ok_or_else(|| "Image Resources 偏移溢出".to_string())?;
        if resources_end > file_size {
            return Err("Image Resources 超出文件范围".into());
        }

        let mut icc_profile = None;
        let mut dpi = None;
        let mut has_real_merged_data = true;
        let mut pos = resources_start;
        while pos < resources_end {
            if resources_end - pos < 12 {
                break;
            }
            file.seek(SeekFrom::Start(pos))
                .map_err(|e| format!("定位 Image Resource 失败：{e}"))?;
            let head = read_array::<7, _>(&mut file)
                .map_err(|e| format!("读取 Image Resource 头失败：{e}"))?;
            if &head[..4] != b"8BIM" && &head[..4] != b"8B64" {
                return Err("Image Resource 签名无效".into());
            }
            let id = u16::from_be_bytes([head[4], head[5]]);
            let name_block = (u64::from(head[6]) + 2) & !1u64;
            let size_pos = pos + 6 + name_block;
            let data_pos = size_pos + 4;
            if data_pos > resources_end {
                return Err("Image Resource 数据位置越界".into());
            }
            file.seek(SeekFrom::Start(size_pos))
                .map_err(|e| format!("定位 Image Resource 大小失败：{e}"))?;
            let data_len = u32::from_be_bytes(
                read_array::<4, _>(&mut file)
                    .map_err(|e| format!("读取 Image Resource 大小失败：{e}"))?,
            );
            let next = data_pos
                .checked_add((u64::from(data_len) + 1) & !1u64)
                .ok_or_else(|| "Image Resource 偏移溢出".to_string())?;
            if next > resources_end {
                return Err("Image Resource 数据超出资源区".into());
            }
            if id == 0x040F && data_len > 0 && data_len <= MAX_ICC_BYTES {
                file.seek(SeekFrom::Start(data_pos))
                    .map_err(|e| format!("定位 ICC 数据失败：{e}"))?;
                let len = usize::try_from(data_len).map_err(|_| "ICC 长度溢出".to_string())?;
                icc_profile = Some(read_exact_vec(&mut file, len)?);
            } else if id == 0x03ED && data_len >= 16 {
                file.seek(SeekFrom::Start(data_pos))
                    .map_err(|e| format!("定位 ResolutionInfo 失败：{e}"))?;
                let res = read_array::<16, _>(&mut file)
                    .map_err(|e| format!("读取 ResolutionInfo 失败：{e}"))?;
                let h_fixed = u32::from_be_bytes([res[0], res[1], res[2], res[3]]);
                let v_fixed = u32::from_be_bytes([res[8], res[9], res[10], res[11]]);
                let h_dpi = ((u64::from(h_fixed) + 32768) >> 16) as u32;
                let v_dpi = ((u64::from(v_fixed) + 32768) >> 16) as u32;
                if h_dpi > 0 && v_dpi > 0 {
                    dpi = Some((h_dpi, v_dpi));
                }
            } else if id == 0x0421 && data_len >= 5 {
                file.seek(SeekFrom::Start(data_pos))
                    .map_err(|e| format!("定位 VersionInfo 失败：{e}"))?;
                let vi = read_array::<5, _>(&mut file)
                    .map_err(|e| format!("读取 VersionInfo 失败：{e}"))?;
                has_real_merged_data = vi[4] != 0;
            }
            pos = next;
        }

        file.seek(SeekFrom::Start(resources_end))
            .map_err(|e| format!("定位 Layer/Mask 区失败：{e}"))?;
        let layer_mask_len = read_section_length(&mut file, length_size)?;
        let section_start = resources_end + length_size;
        let section_end = section_start
            .checked_add(layer_mask_len)
            .ok_or_else(|| "Layer/Mask 区偏移溢出".to_string())?;
        if section_end.checked_add(2).is_none_or(|end| end > file_size) {
            return Err("Layer/Mask 区长度超出文件范围".into());
        }

        let mut count_negative = false;
        let mut has_layer_info = false;
        let mut marked_alpha = false;
        if layer_mask_len >= length_size {
            file.seek(SeekFrom::Start(section_start))
                .map_err(|e| format!("定位图层信息失败：{e}"))?;
            let info_len = read_section_length(&mut file, length_size)?;
            let info_start = section_start + length_size;
            let info_end = info_start
                .checked_add(info_len)
                .ok_or_else(|| "图层信息偏移溢出".to_string())?;
            if info_len > 0 {
                if info_len < 2 || info_end > section_end {
                    return Err("图层信息长度超出 Layer/Mask 区".into());
                }
                let count = i16::from_be_bytes(
                    read_array::<2, _>(&mut file).map_err(|e| format!("读取图层数量失败：{e}"))?,
                );
                if count == i16::MIN {
                    return Err("图层数量无效".into());
                }
                has_layer_info = true;
                count_negative = count < 0;
            }
            if info_end <= section_end {
                let mut cur = info_end;
                if section_end - cur >= 4 {
                    file.seek(SeekFrom::Start(cur))
                        .map_err(|e| format!("定位全局蒙版长度失败：{e}"))?;
                    let gm_len = u64::from(u32::from_be_bytes(
                        read_array::<4, _>(&mut file)
                            .map_err(|e| format!("读取全局蒙版长度失败：{e}"))?,
                    ));
                    cur = cur + 4 + gm_len;
                    while cur + 12 <= section_end {
                        file.seek(SeekFrom::Start(cur))
                            .map_err(|e| format!("定位全局附加信息失败：{e}"))?;
                        let hdr = read_array::<12, _>(&mut file)
                            .map_err(|e| format!("读取全局附加信息头失败：{e}"))?;
                        if &hdr[..4] != b"8BIM" && &hdr[..4] != b"8B64" {
                            break;
                        }
                        let key = [hdr[4], hdr[5], hdr[6], hdr[7]];
                        let psd_version = if version == 2 {
                            rust_motion_psd::Version::Psb
                        } else {
                            rust_motion_psd::Version::Psd
                        };
                        let long_len = rust_motion_psd::tagged::uses_long_length(psd_version, &key);
                        let (dlen, hdr_extra) = if long_len {
                            if cur + 16 > section_end {
                                break;
                            }
                            let hi = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64;
                            let lo = u32::from_be_bytes(
                                read_array::<4, _>(&mut file)
                                    .map_err(|e| format!("读取附加信息长度失败：{e}"))?,
                            ) as u64;
                            ((hi << 32) | lo, 4u64)
                        } else {
                            (
                                u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64,
                                0u64,
                            )
                        };
                        if matches!(&key, b"Mtrn" | b"Mt16" | b"Mt32") {
                            marked_alpha = true;
                        }
                        let data_start = cur + 12 + hdr_extra;
                        let padded = dlen.saturating_add(3) & !3;
                        let next_cur = data_start.saturating_add(padded);
                        if next_cur <= cur || next_cur > section_end {
                            break;
                        }
                        cur = next_cur;
                    }
                }
            }
        }
        let merged_alpha = if channels <= color_channels {
            false
        } else if has_layer_info {
            count_negative || marked_alpha
        } else {
            true
        };
        if has_layer_info && channels > color_channels && !merged_alpha {
            return Err("合并图存在额外通道但未标记 merged alpha，回退完整解码".into());
        }
        if merged_alpha && channels < color_channels + 1 {
            return Err("PSD 合并 alpha 通道缺失".into());
        }

        file.seek(SeekFrom::Start(section_end))
            .map_err(|e| format!("定位合并图像数据失败：{e}"))?;
        let compression = u16::from_be_bytes(
            read_array::<2, _>(&mut file).map_err(|e| format!("读取合并图压缩方式失败：{e}"))?,
        );

        let total_rows_u64 = u64::from(channels) * u64::from(height);
        let total_rows =
            usize::try_from(total_rows_u64).map_err(|_| "行数超出地址空间".to_string())?;
        let mut row_offsets = Vec::new();
        row_offsets
            .try_reserve_exact(if matches!(compression, 0 | 1) {
                total_rows + 1
            } else {
                0
            })
            .map_err(|_| "行偏移表内存分配失败".to_string())?;

        let mode = match compression {
            1 => {
                let count_size = if version == 2 { 4u64 } else { 2u64 };
                let table_bytes = total_rows_u64
                    .checked_mul(count_size)
                    .ok_or_else(|| "RLE 行表字节数溢出".to_string())?;
                let table_start = file
                    .stream_position()
                    .map_err(|e| format!("定位 RLE 行表失败：{e}"))?;
                let stream_base = table_start
                    .checked_add(table_bytes)
                    .ok_or_else(|| "RLE 数据起点溢出".to_string())?;
                if stream_base > file_size {
                    return Err("RLE 行长度表超出文件范围".into());
                }
                let table_len =
                    usize::try_from(table_bytes).map_err(|_| "RLE 行表超出地址空间".to_string())?;
                let table = read_exact_vec(&mut file, table_len)?;
                let mut offset = stream_base;
                row_offsets.push(offset);
                if count_size == 4 {
                    for chunk in table.chunks_exact(4) {
                        let count =
                            u64::from(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                        offset = offset
                            .checked_add(count)
                            .ok_or_else(|| "RLE 偏移累加溢出".to_string())?;
                        if offset > file_size {
                            return Err("RLE 行数据超出文件末尾".into());
                        }
                        row_offsets.push(offset);
                    }
                } else {
                    for chunk in table.chunks_exact(2) {
                        let count = u64::from(u16::from_be_bytes([chunk[0], chunk[1]]));
                        offset = offset
                            .checked_add(count)
                            .ok_or_else(|| "RLE 偏移累加溢出".to_string())?;
                        if offset > file_size {
                            return Err("RLE 行数据超出文件末尾".into());
                        }
                        row_offsets.push(offset);
                    }
                }
                if row_offsets.len() != total_rows + 1 {
                    return Err("RLE 行偏移表长度不完整".into());
                }
                CompressionMode::Rle
            }
            0 => {
                let stream_base = section_end + 2;
                let raw_bytes = total_rows_u64
                    .checked_mul(row_bytes_u64)
                    .ok_or_else(|| "Raw 像素字节数溢出".to_string())?;
                if stream_base
                    .checked_add(raw_bytes)
                    .is_none_or(|end| end > file_size)
                {
                    return Err("Raw 合并图像素数据超出文件末尾".into());
                }
                let mut offset = stream_base;
                row_offsets.push(offset);
                for _ in 0..total_rows_u64 {
                    offset += row_bytes_u64;
                    row_offsets.push(offset);
                }
                CompressionMode::Raw
            }
            2 | 3 => {
                let offset = file
                    .stream_position()
                    .map_err(|e| format!("定位 ZIP 数据流失败：{e}"))?;
                let length = file_size.saturating_sub(offset);
                if length == 0 {
                    return Err("ZIP 合并图数据为空".into());
                }
                let max_uncompressed = total_rows_u64.saturating_mul(row_bytes_u64);
                if max_uncompressed > (16 << 30) {
                    return Err("ZIP 合并图解压尺寸过大".into());
                }
                CompressionMode::Zip {
                    offset,
                    length,
                    prediction: compression == 3,
                }
            }
            c => {
                return Err(format!("合并图压缩方式 {c} 不支持按行局部解码"));
            }
        };

        Ok(Self {
            width,
            height,
            channels,
            depth,
            color_mode,
            icc_profile,
            dpi,
            file,
            mode,
            row_bytes,
            row_offsets,
            color_channels,
            merged_alpha,
            has_real_merged_data,
            palette,
            read_buf: Vec::new(),
            row_buf: vec![0u8; row_bytes],
            zip_cursor: None,
            #[cfg(test)]
            zip_inflated_bytes: 0,
        })
    }

    /// 是否存在合并 alpha 通道（透明度覆盖通道）。
    pub fn has_merged_alpha(&self) -> bool {
        self.merged_alpha
    }

    /// 资源 0x0421 (VersionInfo) 标记的 `hasRealMergedData`；为 `false` 时合并图只是占位空白。
    pub fn has_real_merged_data(&self) -> bool {
        self.has_real_merged_data
    }

    /// 解码合并图区域 `[x0, x0 + w) x [y0, y0 + h)` 为裁剪后的 `w * h` RGBA8 图像。
    pub fn decode_region_rgba(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
    ) -> Result<RgbaImage, String> {
        self.decode_region_rgba_cancellable(x0, y0, w, h, &|| false)
    }

    /// 带取消回调的区域 RGBA 解码；在分条带边界与平面读取前后检查 `cancel`。
    pub fn decode_region_rgba_cancellable(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        if cancel() {
            return Err("已取消".into());
        }
        self.check_rect(x0, y0, w, h)?;
        let pixels = usize::try_from(u64::from(w) * u64::from(h))
            .map_err(|_| "区域像素数溢出".to_string())?;
        let byte_len = pixels
            .checked_mul(4)
            .ok_or_else(|| "区域字节数溢出".to_string())?;
        let mut out = Vec::new();
        out.try_reserve_exact(byte_len)
            .map_err(|_| "RGBA 输出缓冲分配失败".to_string())?;
        out.resize(byte_len, 255);

        if self.color_mode == 4 {
            if matches!(self.mode, CompressionMode::Zip { .. }) {
                let mut cmyk = vec![0u8; pixels * 4];
                self.decode_cmyk_zip_region(x0, y0, w, h, &mut cmyk, &mut out, cancel)?;
            } else {
                let mut cmyk = vec![0u8; pixels * 4];
                self.decode_planes_into(
                    &[(0, 0), (1, 1), (2, 2), (3, 3)],
                    x0, y0, w, h, &mut cmyk, 4, cancel,
                )?;
                crate::color_mgmt::psd_stored_cmyk_to_rgba(
                    &cmyk,
                    &mut out,
                    pixels,
                    self.icc_profile.as_deref(),
                )?;
                if self.merged_alpha {
                    self.decode_planes_into(
                        &[(usize::from(self.color_channels), 3)],
                        x0, y0, w, h, &mut out, 4, cancel,
                    )?;
                }
            }
            if cancel() {
                return Err("已取消".into());
            }
            return RgbaImage::from_raw(w, h, out)
                .ok_or_else(|| "RGBA 图像缓冲尺寸不匹配".to_string());
        }

        match self.color_mode {
            0 | 1 | 8 => {
                let mut targets = vec![(0usize, 0usize)];
                if self.merged_alpha {
                    targets.push((usize::from(self.color_channels), 3));
                }
                self.decode_planes_into(&targets, x0, y0, w, h, &mut out, 4, cancel)?;
                for px in out.chunks_exact_mut(4) {
                    let v = px[0];
                    px[1] = v;
                    px[2] = v;
                }
            }
            2 => {
                let mut targets = vec![(0usize, 0usize)];
                if self.merged_alpha {
                    targets.push((usize::from(self.color_channels), 3));
                }
                self.decode_planes_into(&targets, x0, y0, w, h, &mut out, 4, cancel)?;
                for px in out.chunks_exact_mut(4) {
                    let idx = usize::from(px[0]);
                    let r = self.palette[idx];
                    let g = self.palette[256 + idx];
                    let b = self.palette[512 + idx];
                    px[0] = r;
                    px[1] = g;
                    px[2] = b;
                }
            }
            3 | 9 => {
                let mut targets: Vec<(usize, usize)> = (0..3usize).map(|k| (k, k)).collect();
                if self.merged_alpha {
                    targets.push((usize::from(self.color_channels), 3));
                }
                self.decode_planes_into(&targets, x0, y0, w, h, &mut out, 4, cancel)?;
                if self.color_mode == 3 && self.merged_alpha {
                    for px in out.chunks_exact_mut(4) {
                        let a = u32::from(px[3]);
                        for c in px.iter_mut().take(3) {
                            if a == 0 {
                                *c = 0;
                            } else {
                                let straight = ((u32::from(*c) + a).saturating_sub(255) * 255
                                    + a / 2)
                                    .checked_div(a)
                                    .unwrap_or(0);
                                *c = straight.min(255) as u8;
                            }
                        }
                    }
                } else if self.color_mode == 9 {
                    for px in out.chunks_exact_mut(4) {
                        let (r, g, b) = lab_to_srgb_u8(px[0], px[1], px[2]);
                        px[0] = r;
                        px[1] = g;
                        px[2] = b;
                    }
                }
            }
            m => return Err(format!("不支持的色彩模式：{m}")),
        }

        if cancel() {
            return Err("已取消".into());
        }
        RgbaImage::from_raw(w, h, out).ok_or_else(|| "RGBA 图像缓冲尺寸不匹配".to_string())
    }


    pub fn decode_region_alpha(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        self.decode_region_alpha_cancellable(x0, y0, w, h, &|| false)
    }

    pub fn decode_region_alpha_cancellable(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<u8>>, String> {
        if !self.merged_alpha {
            return Ok(None);
        }
        if cancel() {
            return Err("已取消".into());
        }
        self.check_rect(x0, y0, w, h)?;
        let pixels = usize::try_from(u64::from(w) * u64::from(h))
            .map_err(|_| "区域像素数溢出".to_string())?;
        let mut out = vec![0u8; pixels];
        self.decode_planes_into(
            &[(usize::from(self.color_channels), 0)],
            x0,
            y0,
            w,
            h,
            &mut out,
            1,
            cancel,
        )?;
        Ok(Some(out))
    }

    /// 返回 CMYK 合并图原始通道字节（文件中的存储值，255 表示无油墨），每像素 4 字节。
    pub fn decode_region_cmyk(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, String> {
        if self.color_mode != 4 {
            return Err(format!(
                "decode_region_cmyk 仅支持 CMYK，当前色彩模式为 {}",
                self.color_mode
            ));
        }
        self.decode_region_cmyk_cancellable(x0, y0, w, h, &|| false)
    }

    pub fn decode_region_cmyk_cancellable(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, String> {
        self.check_rect(x0, y0, w, h)?;
        let pixels = usize::try_from(u64::from(w) * u64::from(h))
            .map_err(|_| "区域像素数溢出".to_string())?;
        let byte_len = pixels
            .checked_mul(4)
            .ok_or_else(|| "CMYK 区域字节数溢出".to_string())?;
        let mut out = Vec::new();
        out.try_reserve_exact(byte_len)
            .map_err(|_| "CMYK 输出缓冲分配失败".to_string())?;
        out.resize(byte_len, 0);
        self.decode_planes_into(
            &[(0, 0), (1, 1), (2, 2), (3, 3)],
            x0,
            y0,
            w,
            h,
            &mut out,
            4,
            cancel,
        )?;
        Ok(out)
    }

    /// 解码 CMYK 合并图并转 RGBA：ZIP 模式下颜色与合并 alpha 一趟流式解压完成，全程响应 `cancel`。
    pub fn decode_region_cmyk_rgba_cancellable(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        if self.color_mode != 4 {
            return Err(format!(
                "CMYK 解码仅支持 CMYK 色彩模式，当前为 {}",
                self.color_mode
            ));
        }
        self.check_rect(x0, y0, w, h)?;
        let pixels = usize::try_from(u64::from(w) * u64::from(h))
            .map_err(|_| "区域像素数溢出".to_string())?;
        let mut cmyk = Vec::new();
        cmyk.try_reserve_exact(pixels * 4)
            .map_err(|_| "CMYK 输出缓冲分配失败".to_string())?;
        cmyk.resize(pixels * 4, 0);
        let mut raw = vec![255u8; pixels * 4];
        let with_alpha = self.merged_alpha;
        if matches!(self.mode, CompressionMode::Zip { .. }) {
            self.decode_cmyk_zip_region(x0, y0, w, h, &mut cmyk, &mut raw, cancel)?;
        } else {
            self.decode_planes_into(
                &[(0, 0), (1, 1), (2, 2), (3, 3)],
                x0, y0, w, h, &mut cmyk, 4, cancel,
            )?;
            crate::color_mgmt::psd_stored_cmyk_to_rgba(
                &cmyk,
                &mut raw,
                pixels,
                self.icc_profile.as_deref(),
            )?;
            if with_alpha {
                self.decode_planes_into(
                    &[(usize::from(self.color_channels), 3)],
                    x0, y0, w, h, &mut raw, 4, cancel,
                )?;
            }
        }
        if cancel() {
            return Err("已取消".into());
        }
        RgbaImage::from_raw(w, h, raw).ok_or_else(|| "CMYK 区域 RGBA 尺寸不匹配".into())
    }

    /// ZIP CMYK 区域：CMYK 4 平面写入 `cmyk`，alpha 平面先解到行内再暂存到 `cmyk` 尾部？不——
    /// 颜色转换必须在 C/M/Y/K 齐了之后才能做，而 alpha 平面（通道 4）排在 K（通道 3）之后。
    /// 为避免重开流，alpha 行先直接写到一块独立的 `pixels` 字节缓冲，颜色 4 平面流式转好后再回填 alpha。
    fn decode_cmyk_zip_region(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cmyk: &mut [u8],
        out: &mut [u8],
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let pixels = (w as usize) * (h as usize);
        let mut alpha = if self.merged_alpha {
            vec![255u8; pixels]
        } else {
            Vec::new()
        };
        let depth = self.depth;
        let w_usize = w as usize;
        let cc = usize::from(self.color_channels);
        let mut planes = vec![0usize, 1, 2, 3];
        if self.merged_alpha {
            planes.push(cc);
        }
        self.stream_zip_rows(
            y0,
            y0 + h,
            &planes,
            cancel,
            |plane, r, row| {
                let r_rel = (r - y0) as usize;
                if plane < 4 {
                    let base = r_rel * w_usize * 4 + plane;
                    write_samples_u8(
                        row,
                        x0 as usize,
                        w_usize,
                        depth,
                        &mut cmyk[base..],
                        4,
                    )
                } else {
                    write_samples_u8(
                        row,
                        x0 as usize,
                        w_usize,
                        depth,
                        &mut alpha[r_rel * w_usize..],
                        1,
                    )
                }
            },
        )?;
        if cancel() {
            return Err("已取消".into());
        }
        crate::color_mgmt::psd_stored_cmyk_to_rgba(
            cmyk,
            out,
            pixels,
            self.icc_profile.as_deref(),
        )?;
        if self.merged_alpha {
            for (px, a) in out.chunks_exact_mut(4).zip(alpha.into_iter()) {
                px[3] = a;
            }
        }
        Ok(())
    }

    fn decode_rgba_or_cmyk_band(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        if self.color_mode == 4 {
            self.decode_region_cmyk_rgba_cancellable(x0, y0, w, h, cancel)
        } else {
            self.decode_region_rgba_cancellable(x0, y0, w, h, cancel)
        }
    }

    pub fn decode_fit_rgba(
        &mut self,
        max_edge: u32,
        is_wanted: impl Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        if max_edge == 0 {
            return Err("max_edge 必须大于 0".into());
        }
        let (out_w, out_h) = if self.width.max(self.height) <= max_edge {
            (self.width, self.height)
        } else {
            let longest = u64::from(self.width.max(self.height));
            let ow = (u64::from(self.width) * u64::from(max_edge) / longest).max(1) as u32;
            let oh = (u64::from(self.height) * u64::from(max_edge) / longest).max(1) as u32;
            (ow, oh)
        };

        let out_len = (out_w as usize)
            .checked_mul(out_h as usize)
            .and_then(|v| v.checked_mul(4))
            .ok_or_else(|| "fit 输出像素数溢出".to_string())?;
        let mut out = Vec::new();
        out.try_reserve_exact(out_len)
            .map_err(|_| "fit 输出缓冲分配失败".to_string())?;
        out.resize(out_len, 255);

        let col_bounds: Vec<usize> = (0..=out_w)
            .map(|ox| (u64::from(ox) * u64::from(self.width) / u64::from(out_w)) as usize)
            .collect();
        let sy_bounds: Vec<u32> = (0..=out_h)
            .map(|oy| (u64::from(oy) * u64::from(self.height) / u64::from(out_h)) as u32)
            .collect();

        if let CompressionMode::Zip {
            offset,
            length,
            prediction,
        } = self.mode
        {
            return self.decode_zip_fit_streaming(
                offset,
                length,
                prediction,
                out_w,
                out_h,
                &col_bounds,
                &sy_bounds,
                out,
                &is_wanted,
            );
        }

        // 按源行分块，每块最多 ~32MB 解压后像素；每块读取一次，覆盖其区间内所有输出行
        let rows_per_band = ((32 * 1024 * 1024) / (self.width as usize * 4)).clamp(1, 512) as u32;
        let mut band_src_y = 0u32;
        let mut oy = 0u32;
        while band_src_y < self.height {
            if !is_wanted() {
                return Err("fit 解码被取消".into());
            }
            let band_src_end = (band_src_y + rows_per_band).min(self.height);
            // 推进 oy 到第一个需要本 band 数据的输出行
            while oy < out_h && sy_bounds[oy as usize + 1] <= band_src_y {
                oy += 1;
            }
            if oy >= out_h {
                break;
            }
            // 找完所有完整落在 [band_src_y, band_src_end) 内的输出行
            let mut oy_end = oy;
            while oy_end < out_h && sy_bounds[oy_end as usize + 1] <= band_src_end {
                oy_end += 1;
            }
            // 最后一个输出行如果跨 band 边界，也在这里处理（把所需源行读全）
            let read_end = if oy_end < out_h && sy_bounds[oy_end as usize] < band_src_end {
                let ext_end = sy_bounds[oy_end as usize + 1].min(self.height);
                oy_end += 1;
                ext_end
            } else {
                band_src_end
            };

            let read_y0 = sy_bounds[oy as usize];
            let read_h = read_end.saturating_sub(read_y0).max(1);
            let band =
                self.decode_rgba_or_cmyk_band(0, read_y0, self.width, read_h, &|| !is_wanted())?;
            let band_raw = band.as_raw();
            let stride = self.width as usize * 4;

            let mut cur_oy = oy;
            while cur_oy < oy_end {
                let sy0 = sy_bounds[cur_oy as usize];
                let sy1 = sy_bounds[cur_oy as usize + 1].max(sy0 + 1).min(self.height);
                let dst_row = cur_oy as usize * out_w as usize * 4;
                let y0_in_band = (sy0 - read_y0) as usize;
                let y1_in_band = (sy1 - read_y0) as usize;
                for ox in 0..out_w as usize {
                    let sx0 = col_bounds[ox];
                    let sx1 = col_bounds[ox + 1].max(sx0 + 1).min(self.width as usize);
                    let mut a0 = 0u64;
                    let mut a1 = 0u64;
                    let mut a2 = 0u64;
                    let mut a3 = 0u64;
                    for r in y0_in_band..y1_in_band {
                        let row_base = r * stride;
                        for sx in sx0..sx1 {
                            let i = row_base + sx * 4;
                            a0 += u64::from(band_raw[i]);
                            a1 += u64::from(band_raw[i + 1]);
                            a2 += u64::from(band_raw[i + 2]);
                            a3 += u64::from(band_raw[i + 3]);
                        }
                    }
                    let n = (y1_in_band - y0_in_band) as u64 * (sx1 - sx0) as u64;
                    let dst = dst_row + ox * 4;
                    out[dst] = ((a0 + n / 2) / n) as u8;
                    out[dst + 1] = ((a1 + n / 2) / n) as u8;
                    out[dst + 2] = ((a2 + n / 2) / n) as u8;
                    out[dst + 3] = ((a3 + n / 2) / n) as u8;
                }
                cur_oy += 1;
            }
            oy = oy_end;
            band_src_y = band_src_end;
        }

        RgbaImage::from_raw(out_w, out_h, out).ok_or_else(|| "fit 图像缓冲不匹配".to_string())
    }

    fn check_rect(&self, x0: u32, y0: u32, w: u32, h: u32) -> Result<(), String> {
        if w == 0 || h == 0 {
            return Err("解码区域宽高必须大于 0".into());
        }
        if x0.checked_add(w).is_none_or(|r| r > self.width)
            || y0.checked_add(h).is_none_or(|b| b > self.height)
        {
            return Err(format!(
                "解码区域 [{x0}, {}) x [{y0}, {}) 超出原图 {}x{}",
                x0.saturating_add(w),
                y0.saturating_add(h),
                self.width,
                self.height
            ));
        }
        Ok(())
    }

    fn band_row_count(&self, band_y: u32, end_y: u32, plane_count: usize) -> u32 {
        let rb = self.row_bytes.max(1);
        let by_mem =
            (MAX_IO_BAND_BYTES / (plane_count.max(1) as u64 * rb as u64)).max(1) as u32;
        by_mem.min(512).min(end_y - band_y).max(1)
    }

    fn decode_planes_into(
        &mut self,
        targets: &[(usize, usize)],
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        dst: &mut [u8],
        dst_stride: usize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if targets.is_empty() {
            return Ok(());
        }
        for &(plane, off) in targets {
            let max_plane = self.channels as usize;
            if plane >= max_plane || off >= dst_stride {
                return Err(format!("PSD 通道索引越界：plane={plane}"));
            }
        }

        if matches!(self.mode, CompressionMode::Zip { .. }) {
            let depth = self.depth;
            let w_usize = w as usize;
            let mut plane_list: Vec<usize> = targets.iter().map(|&(p, _)| p).collect();
            plane_list.sort_unstable();
            plane_list.dedup();
            return self.stream_zip_rows(y0, y0 + h, &plane_list, cancel, |plane, r, row| {
                let dst_off = targets
                    .iter()
                    .find(|&&(p, _)| p == plane)
                    .map(|&(_, off)| off)
                    .unwrap_or(0);
                let out_base = ((r - y0) as usize) * w_usize * dst_stride + dst_off;
                write_samples_u8(
                    row,
                    x0 as usize,
                    w_usize,
                    depth,
                    &mut dst[out_base..],
                    dst_stride,
                )
            });
        }

        let required_rows = self.channels as usize * self.height as usize + 1;
        if self.row_offsets.len() < required_rows {
            return Err("PSD 行偏移表不完整".into());
        }

        let mut band_y = y0;
        let end_y = y0 + h;
        while band_y < end_y {
            if cancel() {
                return Err("已取消".into());
            }
            let band_end_y = band_y + self.band_row_count(band_y, end_y, targets.len());
            let is_rle = matches!(self.mode, CompressionMode::Rle);
            let h_usize = self.height as usize;
            for &(plane, dst_off) in targets {
                if cancel() {
                    return Err("已取消".into());
                }
                let first_row = plane * h_usize + band_y as usize;
                let band_start_off = *self
                    .row_offsets
                    .get(first_row)
                    .ok_or_else(|| "PSD 行偏移越界".to_string())?;
                let last_row = plane * h_usize + band_end_y as usize;
                let band_end_off = *self
                    .row_offsets
                    .get(last_row)
                    .ok_or_else(|| "PSD 行偏移越界".to_string())?;
                if band_end_off < band_start_off {
                    return Err("PSD 行偏移逆序".into());
                }
                let compressed_len = usize::try_from(band_end_off - band_start_off)
                    .map_err(|_| "行段字节长度溢出".to_string())?;
                if compressed_len as u64 > MAX_IO_BAND_BYTES.saturating_mul(4) {
                    return Err("PSD 单行段压缩数据过大".into());
                }
                self.read_buf.resize(compressed_len, 0);
                self.file
                    .seek(SeekFrom::Start(band_start_off))
                    .map_err(|e| format!("Seek 通道 {plane} 行 {band_y} 失败：{e}"))?;
                self.file
                    .read_exact(&mut self.read_buf[..compressed_len])
                    .map_err(|e| format!("读取通道 {plane} 行段失败：{e}"))?;

                let mut rel = 0usize;
                for r in band_y..band_end_y {
                    let abs_row = plane * h_usize + r as usize;
                    let row_start = *self
                        .row_offsets
                        .get(abs_row)
                        .ok_or_else(|| "PSD 行偏移越界".to_string())?;
                    let row_end = *self
                        .row_offsets
                        .get(abs_row + 1)
                        .ok_or_else(|| "PSD 行偏移越界".to_string())?;
                    let row_len = usize::try_from(row_end.saturating_sub(row_start))
                        .map_err(|_| "行字节长度溢出".to_string())?;
                    let next_rel = rel
                        .checked_add(row_len)
                        .ok_or_else(|| "行段偏移溢出".to_string())?;
                    let row_src = self
                        .read_buf
                        .get(rel..next_rel)
                        .ok_or_else(|| "行段数据越界".to_string())?;
                    rel = next_rel;

                    let samples: &[u8] = if is_rle {
                        self.row_buf.resize(self.row_bytes, 0);
                        unpackbits(row_src, &mut self.row_buf)?;
                        self.row_buf.as_slice()
                    } else {
                        if row_len != self.row_bytes {
                            return Err("Raw 行长与预期不一致".into());
                        }
                        row_src
                    };

                    let out_base =
                        ((r - y0) as usize) * (w as usize) * dst_stride + dst_off;
                    write_samples_u8(
                        samples,
                        x0 as usize,
                        w as usize,
                        self.depth,
                        &mut dst[out_base..],
                        dst_stride,
                    )?;
                }
            }
            band_y = band_end_y;
        }
        Ok(())
    }

    fn reset_zip_cursor(&mut self, offset: u64, length: u64, prediction: bool) {
        self.zip_cursor = Some(ZipCursor {
            offset,
            length,
            prediction,
            decomp: flate2::Decompress::new(true),
            input: vec![0u8; 64 * 1024],
            in_base: 0,
            in_filled: 0,
            stream_read: 0,
            cur_plane: 0,
            cur_row: 0,
            cur_filled: 0,
            chunk_len: 0,
            chunk_pos: 0,
            chunk_buf: vec![0u8; 256 * 1024],
        });
    }

    fn stream_zip_rows<F>(
        &mut self,
        y0: u32,
        y_end: u32,
        planes: &[usize],
        cancel: &dyn Fn() -> bool,
        mut visit: F,
    ) -> Result<(), String>
    where
        F: FnMut(usize, u32, &[u8]) -> Result<(), String>,
    {
        if y_end <= y0 || planes.is_empty() {
            return Ok(());
        }
        let CompressionMode::Zip {
            offset,
            length,
            prediction,
        } = self.mode
        else {
            return Err("内部错误：非 ZIP 流调用 stream_zip_rows".into());
        };
        let rb = self.row_bytes;
        let h_usize = self.height as usize;
        let depth = self.depth;
        let mut sorted_planes = planes.to_vec();
        sorted_planes.sort_unstable();
        sorted_planes.dedup();
        if sorted_planes.last().copied().unwrap_or(0) >= self.channels as usize {
            return Err("ZIP 平面索引越界".into());
        }
        let first_want_plane = sorted_planes[0];
        let min_wanted_global_row =
            first_want_plane as u64 * h_usize as u64 + u64::from(y0);
        // 游标当前行（尚未开始组装或组装了一半的行）在全局流中的位置；
        // 只有游标尚未越过本次请求的最早目标行，才能续传而不漏掉任何目标平面。
        let can_resume = self.zip_cursor.as_ref().is_some_and(|c| {
            c.offset == offset
                && c.length == length
                && c.prediction == prediction
                && (c.cur_plane as u64 * h_usize as u64 + u64::from(c.cur_row))
                    <= min_wanted_global_row
        });
        if !can_resume {
            self.reset_zip_cursor(offset, length, prediction);
        }

        let mut remaining = sorted_planes.len() * (y_end - y0) as usize;
        let mut cur = self.zip_cursor.take().ok_or("ZIP 游标缺失")?;
        let mut line_buf = std::mem::take(&mut self.row_buf);
        if line_buf.len() != rb {
            line_buf.resize(rb, 0);
        }

        let result = (|| -> Result<(), String> {
            while remaining > 0 {
                if cancel() {
                    return Err("已取消".into());
                }
                if cur.chunk_pos >= cur.chunk_len {
                    let initial_start =
                        (cur.decomp.total_in().saturating_sub(cur.in_base)) as usize;
                    let need_refill = initial_start >= cur.in_filled;
                    if need_refill {
                        if cur.stream_read >= cur.length {
                            return Err("PSD ZIP 合并图流提前结束".into());
                        }
                        let want = ((cur.length - cur.stream_read)
                            .min(cur.input.len() as u64)) as usize;
                        self.file
                            .seek(SeekFrom::Start(cur.offset + cur.stream_read))
                            .map_err(|e| format!("Seek ZIP 流失败：{e}"))?;
                        self.file
                            .read_exact(&mut cur.input[..want])
                            .map_err(|e| format!("读取 ZIP 合并图数据失败：{e}"))?;
                        cur.stream_read += want as u64;
                        cur.in_base = cur.decomp.total_in();
                        cur.in_filled = want;
                    }

                    let start_idx =
                        (cur.decomp.total_in().saturating_sub(cur.in_base)) as usize;
                    let before_in = cur.decomp.total_in();
                    let before_out = cur.decomp.total_out();
                    let out_cap = cur.chunk_buf.len();
                    let status = cur
                        .decomp
                        .decompress(
                            &cur.input[start_idx.min(cur.in_filled)..cur.in_filled],
                            &mut cur.chunk_buf[..out_cap],
                            flate2::FlushDecompress::None,
                        )
                        .map_err(|e| format!("PSD ZIP 解压失败：{e}"))?;
                    let produced =
                        (cur.decomp.total_out().saturating_sub(before_out)) as usize;
                    #[cfg(test)]
                    {
                        self.zip_inflated_bytes += produced;
                    }
                    cur.chunk_len = produced;
                    cur.chunk_pos = 0;

                    if produced == 0 {
                        if status == flate2::Status::StreamEnd {
                            return Err("PSD ZIP 合并图解压字节数不足".into());
                        }
                        if before_in == cur.decomp.total_in() {
                            return Err("PSD ZIP 解压停滞".into());
                        }
                        continue;
                    }
                }

                let produced = cur.chunk_len;
                while cur.chunk_pos < produced {
                    if cur.cur_plane >= self.channels as usize {
                        return Err("PSD ZIP 合并图解压数据超出预期".into());
                    }
                    let need = rb - cur.cur_filled;
                    let avail = produced - cur.chunk_pos;
                    let take = need.min(avail);
                    let dst_start = cur.cur_filled;
                    line_buf[dst_start..dst_start + take].copy_from_slice(
                        &cur.chunk_buf[cur.chunk_pos..cur.chunk_pos + take],
                    );
                    cur.cur_filled += take;
                    cur.chunk_pos += take;
                    if cur.cur_filled == rb {
                        let done_plane = cur.cur_plane;
                        let done_row = cur.cur_row;
                        if prediction {
                            unpredict_row(&mut line_buf, self.width as usize, depth)?;
                        }
                        if sorted_planes.binary_search(&done_plane).is_ok()
                            && done_row >= y0
                            && done_row < y_end
                        {
                            visit(done_plane, done_row, &line_buf)?;
                            remaining -= 1;
                        }
                        cur.cur_filled = 0;
                        cur.cur_row += 1;
                        if cur.cur_row >= self.height {
                            cur.cur_row = 0;
                            cur.cur_plane += 1;
                        }
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
            Ok(())
        })();

        self.row_buf = line_buf;
        self.zip_cursor = Some(cur);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_zip_fit_streaming(
        &mut self,
        offset: u64,
        length: u64,
        prediction: bool,
        out_w: u32,
        out_h: u32,
        col_bounds: &[usize],
        sy_bounds: &[u32],
        mut out: Vec<u8>,
        is_wanted: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        let depth = self.depth;
        let color_channels = self.color_channels;
        let merged_alpha = self.merged_alpha;
        let mode = self.color_mode;
        let w_usize = self.width as usize;

        let (targets, is_cmyk): (Vec<(usize, usize)>, bool) = if mode == 4 {
            let mut t = vec![(0, 0), (1, 1), (2, 2), (3, 3)];
            if merged_alpha {
                t.push((usize::from(color_channels), 4));
            }
            (t, true)
        } else {
            let mut t = match mode {
                0 | 1 | 2 | 8 => vec![(0usize, 0usize)],
                _ => (0..3usize).map(|k| (k, k)).collect(),
            };
            if merged_alpha {
                t.push((usize::from(color_channels), 3));
            }
            (t, false)
        };

        let mut alpha_tmp = if is_cmyk && merged_alpha {
            Some(vec![255u8; out_w as usize * out_h as usize])
        } else {
            None
        };
        let n_channels = targets.len();
        let mut acc = vec![0u64; n_channels * out_w as usize];
        let mut cur_oy = vec![0usize; n_channels];

        let _ = (offset, length, prediction);
        let plane_indices: Vec<usize> = targets.iter().map(|&(p, _)| p).collect();
        self.stream_zip_rows(
            0,
            self.height,
            &plane_indices,
            &|| !is_wanted(),
            |plane_idx_src, r, row| {
                let Some(channel_slot) = targets
                    .iter()
                    .position(|&(p, _)| p == plane_idx_src)
                else {
                    return Ok(());
                };
                let dst_off = targets[channel_slot].1;
                if !is_wanted() {
                    return Err("fit 解码被取消".into());
                }
                let sample_at = |x: usize| -> u64 {
                    match depth {
                        1 => {
                            let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                            if bit == 1 { 0 } else { 255 }
                        }
                        8 => u64::from(row[x]),
                        16 => {
                            let hi = row[2 * x];
                            let lo = row[2 * x + 1];
                            u64::from(
                                ((u32::from(u16::from_be_bytes([hi, lo])) * 255 + 32767) / 65535)
                                    as u8,
                            )
                        }
                        _ => 255,
                    }
                };
                let mut oy = cur_oy[channel_slot];
                while oy + 1 < out_h as usize && r >= sy_bounds[oy + 1] {
                    oy += 1;
                }
                cur_oy[channel_slot] = oy;

                for ox in 0..out_w as usize {
                    let sx0 = col_bounds[ox];
                    let sx1 = col_bounds[ox + 1].max(sx0 + 1).min(w_usize);
                    let mut sum = 0u64;
                    for sx in sx0..sx1 {
                        sum += sample_at(sx);
                    }
                    acc[channel_slot * out_w as usize + ox] += sum;
                }

                while oy < out_h as usize && sy_bounds[oy + 1] <= r + 1 {
                    let n_rows = u64::from((sy_bounds[oy + 1] - sy_bounds[oy]).max(1));
                    if let Some(a) = alpha_tmp.as_mut().filter(|_| dst_off == 4) {
                        for ox in 0..out_w as usize {
                            let sx0 = col_bounds[ox];
                            let sx1 = col_bounds[ox + 1].max(sx0 + 1).min(w_usize);
                            let n = n_rows * (sx1 - sx0) as u64;
                            a[oy * out_w as usize + ox] =
                                ((acc[channel_slot * out_w as usize + ox] + n / 2) / n) as u8;
                        }
                    } else {
                        for ox in 0..out_w as usize {
                            let sx0 = col_bounds[ox];
                            let sx1 = col_bounds[ox + 1].max(sx0 + 1).min(w_usize);
                            let n = n_rows * (sx1 - sx0) as u64;
                            out[(oy * out_w as usize + ox) * 4 + dst_off] =
                                ((acc[channel_slot * out_w as usize + ox] + n / 2) / n) as u8;
                        }
                    }
                    for ox in 0..out_w as usize {
                        acc[channel_slot * out_w as usize + ox] = 0;
                    }
                    oy += 1;

                }
                cur_oy[channel_slot] = oy;
                Ok(())
            },
        )?;

        if is_cmyk {
            let n = (out_w as usize) * (out_h as usize);
            let mut rgba = vec![255u8; n * 4];
            crate::color_mgmt::psd_stored_cmyk_to_rgba(
                &out,
                &mut rgba,
                n,
                self.icc_profile.as_deref(),
            )?;
            if let Some(a) = &alpha_tmp {
                for (px, &av) in rgba.chunks_exact_mut(4).zip(a.iter()) {
                    px[3] = av;
                }
            }
            return RgbaImage::from_raw(out_w, out_h, rgba)
                .ok_or_else(|| "fit 图像缓冲不匹配".to_string());
        }

        for px in out.chunks_exact_mut(4) {
            match mode {
                0 | 1 | 8 | 2 => {
                    px[1] = px[0];
                    px[2] = px[0];
                    if mode == 2 {
                        let idx = usize::from(px[0]);
                        px[0] = self.palette[idx];
                        px[1] = self.palette[256 + idx];
                        px[2] = self.palette[512 + idx];
                    }
                }
                3 => {
                    if merged_alpha {
                        let a = u32::from(px[3]);
                        for ch in px.iter_mut().take(3) {
                            if a == 0 {
                                *ch = 0;
                            } else {
                                let straight =
                                    ((u32::from(*ch) + a).saturating_sub(255) * 255 + a / 2)
                                        .checked_div(a)
                                        .unwrap_or(0);
                                *ch = straight.min(255) as u8;
                            }
                        }
                    }
                }
                9 => {
                    let (rr, gg, bb) = lab_to_srgb_u8(px[0], px[1], px[2]);
                    px[0] = rr;
                    px[1] = gg;
                    px[2] = bb;
                }
                _ => {}
            }
        }
        RgbaImage::from_raw(out_w, out_h, out).ok_or_else(|| "fit 图像缓冲不匹配".to_string())
    }
}

fn write_samples_u8(
    samples: &[u8],
    x0: usize,
    w: usize,
    depth: u16,
    dst_row: &mut [u8],
    dst_stride: usize,
) -> Result<(), String> {
    for col in 0..w {
        let x = x0 + col;
        let sample = match depth {
            1 => {
                let byte = *samples.get(x / 8).ok_or_else(|| "行数据过短".to_string())?;
                let bit = (byte >> (7 - (x % 8))) & 1;
                if bit == 1 { 0 } else { 255 }
            }
            8 => *samples.get(x).ok_or_else(|| "行数据过短".to_string())?,
            16 => {
                let i = x * 2;
                let hi = *samples.get(i).ok_or_else(|| "行数据过短".to_string())?;
                let lo = *samples.get(i + 1).ok_or_else(|| "行数据过短".to_string())?;
                let v = u16::from_be_bytes([hi, lo]);
                ((u32::from(v) * 255 + 32767) / 65535) as u8
            }
            _ => return Err(format!("不支持的位深 {depth}")),
        };
        let idx = col * dst_stride;
        *dst_row
            .get_mut(idx)
            .ok_or_else(|| "输出缓冲越界".to_string())? = sample;
    }
    Ok(())
}

fn unpredict_row(row: &mut [u8], width: usize, depth: u16) -> Result<(), String> {
    match depth {
        1 | 8 => {
            for i in 1..row.len() {
                row[i] = row[i].wrapping_add(row[i - 1]);
            }
            Ok(())
        }
        16 => {
            if row.len() < width.saturating_mul(2) {
                return Err("16-bit 预测行长度不足".into());
            }
            for i in 1..width {
                let a = u16::from_be_bytes([row[2 * i], row[2 * i + 1]]);
                let b = u16::from_be_bytes([row[2 * i - 2], row[2 * i - 1]]);
                row[2 * i..2 * i + 2].copy_from_slice(&a.wrapping_add(b).to_be_bytes());
            }
            Ok(())
        }
        d => Err(format!("不支持的预测位深 {d}")),
    }
}

fn read_array<const N: usize, R: Read>(r: &mut R) -> std::io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_section_length(file: &mut File, length_size: u64) -> Result<u64, String> {
    if length_size == 4 {
        Ok(u64::from(u32::from_be_bytes(
            read_array::<4, _>(file).map_err(|e| format!("读取区段长度失败：{e}"))?,
        )))
    } else {
        Ok(u64::from_be_bytes(
            read_array::<8, _>(file).map_err(|e| format!("读取区段长度失败：{e}"))?,
        ))
    }
}

fn read_exact_vec(file: &mut File, len: usize) -> Result<Vec<u8>, String> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| format!("分配 {len} 字节缓冲失败"))?;
    v.resize(len, 0);
    file.read_exact(&mut v)
        .map_err(|e| format!("读取 {len} 字节数据失败：{e}"))?;
    Ok(v)
}

fn lab_to_srgb_u8(l_byte: u8, a_byte: u8, b_byte: u8) -> (u8, u8, u8) {
    let l = f64::from(l_byte) * 100.0 / 255.0;
    let a = f64::from(a_byte) - 128.0;
    let b = f64::from(b_byte) - 128.0;
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inv = |t: f64| {
        let t3 = t * t * t;
        if t3 > 0.008_856 {
            t3
        } else {
            (t - 16.0 / 116.0) / 7.787
        }
    };
    let x = 0.95047 * inv(fx);
    let y = if l > 8.0 {
        ((l + 16.0) / 116.0).powi(3)
    } else {
        l / 903.3
    };
    let z = 1.08883 * inv(fz);

    let lin_r = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
    let lin_g = -0.9692660 * x + 1.8760108 * y + 0.0415560 * z;
    let lin_b = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
    let gamma = |v: f64| {
        let c = v.clamp(0.0, 1.0);
        if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    };
    (
        (gamma(lin_r) * 255.0).round() as u8,
        (gamma(lin_g) * 255.0).round() as u8,
        (gamma(lin_b) * 255.0).round() as u8,
    )
}

fn unpackbits(src: &[u8], dst: &mut [u8]) -> Result<(), String> {
    let mut si = 0usize;
    let mut di = 0usize;
    while di < dst.len() {
        let Some(&h) = src.get(si) else {
            return Err("PackBits 行数据提前结束".into());
        };
        si += 1;
        let n = h as i8;
        if n >= 0 {
            let len = n as usize + 1;
            if di + len > dst.len() {
                return Err("PackBits 字面量超出目标行长度".into());
            }
            let end = si
                .checked_add(len)
                .ok_or_else(|| "PackBits 偏移溢出".to_string())?;
            let lit = src
                .get(si..end)
                .ok_or_else(|| "PackBits 字面量截断".to_string())?;
            dst[di..di + len].copy_from_slice(lit);
            si = end;
            di += len;
        } else if n != -128 {
            let len = (1i16 - i16::from(n)) as usize;
            if di + len > dst.len() {
                return Err("PackBits 重复段超出目标行长度".into());
            }
            let Some(&b) = src.get(si) else {
                return Err("PackBits 重复段截断".into());
            };
            si += 1;
            dst[di..di + len].fill(b);
            di += len;
        }
    }
    Ok(())
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be_u16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

/// 只读取 PSD/PSB 头部与图像资源中的基础元数据；跳过图层记录、通道数据与 ICC 内容分配。
pub fn read_psd_meta(path: &Path) -> Result<crate::decode::FileMeta, String> {
    use crate::decode::{FileMeta, color_mode_name};
    use rust_motion_psd::ColorMode;

    let mut file = File::open(path).map_err(|e| format!("无法打开 PSD：{e}"))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("无法读取大小：{e}"))?
        .len();
    let header = read_array::<26, _>(&mut file).map_err(|e| format!("读取文件头失败：{e}"))?;
    if &header[..4] != b"8BPS" {
        return Err("PSD 签名无效".into());
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    let len_size = match version {
        1 => 4u64,
        2 => 8u64,
        _ => return Err("PSD 版本不支持".into()),
    };
    let max_dimension = if version == 2 { 300_000 } else { 30_000 };
    let channels = be_u16(&header[12..14]);
    let height = be_u32(&header[14..18]);
    let width = be_u32(&header[18..22]);
    let depth = be_u16(&header[22..24]);
    let mode_u16 = be_u16(&header[24..26]);
    if width == 0 || height == 0 || width > max_dimension || height > max_dimension {
        return Err("PSD 尺寸超出范围".into());
    }
    if !(1..=56).contains(&channels) || !matches!(depth, 1 | 8 | 16 | 32) {
        return Err("PSD 通道数或位深无效".into());
    }

    let cmd_pos = file.stream_position().map_err(|e| e.to_string())?;
    let cmd_len = u64::from(u32::from_be_bytes(
        read_array::<4, _>(&mut file).map_err(|e| format!("读取色彩数据长度失败：{e}"))?,
    ));
    let cmd_end = cmd_pos
        .checked_add(4 + cmd_len)
        .ok_or_else(|| "色彩数据区偏移溢出".to_string())?;
    if cmd_end > file_size || (mode_u16 == 2 && cmd_len < 768) {
        return Err("色彩数据区超出文件范围".into());
    }

    let res_len_pos = cmd_end;
    file.seek(SeekFrom::Start(res_len_pos))
        .map_err(|e| format!("定位资源区失败：{e}"))?;
    let res_len = u64::from(u32::from_be_bytes(
        read_array::<4, _>(&mut file).map_err(|e| format!("读取资源区长度失败：{e}"))?,
    ));
    let pos = res_len_pos + 4;
    let res_end = pos.checked_add(res_len).ok_or("资源区溢出")?;
    if res_len > MAX_RESOURCE_BYTES || res_end > file_size {
        return Err("资源区超出文件范围".into());
    }

    let mut dpi_str = String::new();
    let mut icc_present = false;
    let mut has_real_merged = true;
    let mut cursor = pos;
    while cursor < res_end {
        if res_end - cursor < 12 {
            return Err("图像资源头不完整".into());
        }
        file.seek(SeekFrom::Start(cursor))
            .map_err(|e| e.to_string())?;
        let head = read_array::<7, _>(&mut file).map_err(|e| e.to_string())?;
        if &head[..4] != b"8BIM" && &head[..4] != b"8B64" {
            return Err("图像资源签名无效".into());
        }
        let id = be_u16(&head[4..6]);
        let name_block = (u64::from(head[6]) + 2) & !1u64;
        let size_pos = cursor
            .checked_add(6 + name_block)
            .ok_or_else(|| "资源名称偏移溢出".to_string())?;
        let data_pos = size_pos + 4;
        if data_pos > res_end {
            return Err("图像资源头越界".into());
        }
        file.seek(SeekFrom::Start(size_pos))
            .map_err(|e| e.to_string())?;
        let data_len = u64::from(u32::from_be_bytes(
            read_array::<4, _>(&mut file).map_err(|e| e.to_string())?,
        ));
        let padded = data_len
            .checked_add(1)
            .map(|v| v & !1u64)
            .ok_or_else(|| "资源长度溢出".to_string())?;
        let next = data_pos
            .checked_add(padded)
            .ok_or_else(|| "资源数据偏移溢出".to_string())?;
        if next > res_end {
            return Err("图像资源数据越界".into());
        }
        if &head[..4] == b"8BIM" {
            if id == 0x040F && data_len > 0 {
                icc_present = true;
            } else if id == 0x03ED && data_len >= 16 {
                file.seek(SeekFrom::Start(data_pos))
                    .map_err(|e| e.to_string())?;
                let res = read_array::<16, _>(&mut file).map_err(|e| e.to_string())?;
                let h_dpi = (f64::from(be_u32(&res[0..4])) / 65536.0).round();
                if h_dpi > 0.0 {
                    dpi_str = format!("{h_dpi:.0} DPI");
                }
            } else if id == 0x0421 && data_len >= 5 {
                file.seek(SeekFrom::Start(data_pos))
                    .map_err(|e| e.to_string())?;
                let vi = read_array::<5, _>(&mut file).map_err(|e| e.to_string())?;
                has_real_merged = vi[4] != 0;
            }
        }
        cursor = next;
    }

    file.seek(SeekFrom::Start(res_end))
        .map_err(|e| e.to_string())?;
    let section_len = read_section_length(&mut file, len_size)?;
    let section_start = res_end + len_size;
    let section_end = section_start
        .checked_add(section_len)
        .ok_or_else(|| "Layer/Mask 区偏移溢出".to_string())?;
    if section_end > file_size {
        return Err("Layer/Mask 区超出文件".into());
    }

    if section_len >= len_size + 2 {
        file.seek(SeekFrom::Start(section_start))
            .map_err(|e| e.to_string())?;
        let info_len = read_section_length(&mut file, len_size)?;
        let info_start = section_start + len_size;
        let info_end = info_start
            .checked_add(info_len)
            .ok_or_else(|| "图层信息偏移溢出".to_string())?;
        if info_len >= 2 && info_end <= section_end {
            let count = i16::from_be_bytes(
                read_array::<2, _>(&mut file).map_err(|e| e.to_string())?,
            );
            if count == i16::MIN {
                return Err("PSD 图层数量无效".into());
            }
        }
    }

    Ok(FileMeta {
        width,
        height,
        page_count: 1,
        color_mode: color_mode_name(ColorMode::from_u16(mode_u16)).into(),
        bit_depth: format!("{depth} 位/通道"),
        dpi: dpi_str,
        channels,
        icc_present,
        extra: if has_real_merged {
            "合并图实时分块渲染".into()
        } else {
            "内嵌预览（未保存合并图，按 P 用 Photoshop 打开原图）".into()
        },
    })
}

#[cfg(test)]
mod read_psd_meta_tests {
    use super::*;
    use rust_motion_psd::builder::PixelData;
    use rust_motion_psd::{Compression, LayerSpec, PsdBuilder};

    #[test]
    fn reads_meta_with_layer_records_and_skips_icc_alloc() {
        let dir = std::env::temp_dir().join(format!("kv-psd-meta-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("with_layers.psd");
        let mut b = PsdBuilder::new(120, 80)
            .resolution(144.0)
            .resource(rust_motion_psd::resources::ImageResource::new(
                rust_motion_psd::resources::ids::ICC_PROFILE,
                vec![0xABu8; 1024 * 1024],
            ))
            .compression(Compression::Rle);
        b.push_layer(LayerSpec::new(
            "bg",
            0,
            0,
            60,
            40,
            PixelData::Rgba8(vec![120u8; 60 * 40 * 4]),
        ));
        b.composite(PixelData::Rgba8(vec![200u8; 120 * 80 * 4]));
        let mut bytes = b.to_bytes().unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let meta = read_psd_meta(&path).unwrap();
        assert_eq!((meta.width, meta.height), (120, 80));
        assert_eq!(meta.page_count, 1);
        assert!(meta.color_mode.contains("RGB"));
        assert_eq!(meta.bit_depth, "8 位/通道");
        assert_eq!(meta.dpi, "144 DPI");
        assert!(meta.icc_present);
        assert!(meta.channels >= 3);

        // Corrupt Layer/Mask section length to overflow u64 range: must return Err cleanly.
        let cmd_len = u32::from_be_bytes(bytes[26..30].try_into().unwrap()) as usize;
        let res_len_pos = 26 + 4 + cmd_len;
        let res_len = u32::from_be_bytes(bytes[res_len_pos..res_len_pos + 4].try_into().unwrap()) as usize;
        let res_end = res_len_pos + 4 + res_len;
        let len_size = 4usize;
        bytes[res_end..res_end + len_size].copy_from_slice(&u32::MAX.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_psd_meta(&path).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_layer_section_beyond_eof() {
        let dir = std::env::temp_dir().join(format!("kv-psd-meta-eof-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.psd");
        let b = PsdBuilder::new(16, 16).compression(Compression::Raw);
        let mut bytes = b.to_bytes().unwrap();
        let cmd_len = u32::from_be_bytes(bytes[26..30].try_into().unwrap()) as usize;
        let res_len_pos = 26 + 4 + cmd_len;
        let res_len = u32::from_be_bytes(bytes[res_len_pos..res_len_pos + 4].try_into().unwrap()) as usize;
        let sec_pos = res_len_pos + 4 + res_len;
        bytes[sec_pos..sec_pos + 4].copy_from_slice(&0x00ff_ffffu32.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_psd_meta(&path).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_psd_meta_labels_non_real_merged_as_embedded_preview() {
        use rust_motion_psd::builder::PixelData;
        let mut b = PsdBuilder::new(32, 16).compression(Compression::Zip);
        b.composite(PixelData::Rgba8(vec![255u8; 32 * 16 * 4]));
        let bytes = b.to_bytes().unwrap();
        // Inject VersionInfo resource (0x0421) with hasRealMergedData = false into image resources.
        let mut with_vi = Vec::new();
        with_vi.extend_from_slice(&bytes[..26]);
        // Color mode section
        let cmd_len = u32::from_be_bytes(bytes[26..30].try_into().unwrap()) as usize;
        with_vi.extend_from_slice(&bytes[26..30 + cmd_len]);
        let res_pos = 30 + cmd_len;
        let old_res_len = u32::from_be_bytes(bytes[res_pos..res_pos + 4].try_into().unwrap()) as usize;
        let vi_res: Vec<u8> = {
            let mut v = Vec::new();
            v.extend_from_slice(b"8BIM");
            v.extend_from_slice(&0x0421u16.to_be_bytes());
            v.push(0);
            v.push(0);
            v.extend_from_slice(&5u32.to_be_bytes());
            v.extend_from_slice(&[0, 0, 0, 0, 0]); // hasRealMergedData = false
            v.push(0); // even pad
            v
        };
        let new_res_len = old_res_len + vi_res.len();
        with_vi.extend_from_slice(&(new_res_len as u32).to_be_bytes());
        with_vi.extend_from_slice(&bytes[res_pos + 4..res_pos + 4 + old_res_len]);
        with_vi.extend_from_slice(&vi_res);
        with_vi.extend_from_slice(&bytes[res_pos + 4 + old_res_len..]);

        let p = std::env::temp_dir().join(format!("kv-meta-false-{}.psd", std::process::id()));
        std::fs::write(&p, &with_vi).unwrap();
        let meta = read_psd_meta(&p).unwrap();
        assert_eq!((meta.width, meta.height), (32, 16));
        assert!(meta.extra.contains("内嵌预览"), "unexpected extra: {}", meta.extra);
        std::fs::remove_file(&p).ok();
    }
}

#[cfg(test)]
mod psd_color_check_tests {
    use super::*;
    #[test]
    #[ignore = "manual local benchmark"]
    fn compare_222_psd_rows_vs_full_composite() {
        // 手动验证：设置 KV_TEST_PSD 指向真实 PSD 文件后运行。
        let Ok(p_env) = std::env::var("KV_TEST_PSD") else {
            return;
        };
        let p = Path::new(&p_env);
        if !p.exists() {
            return;
        }
        let full = crate::decode::decode_psd(&p).unwrap();
        eprintln!(
            "full composite size={}x{}",
            full.rgba.width(),
            full.rgba.height()
        );
        let mut r = PsdRowReader::open(p).unwrap();
        eprintln!(
            "row reader: w={} h={} color_mode={} merged_alpha={} depth={}",
            r.width, r.height, r.color_mode, r.merged_alpha, r.depth
        );
        // decode_psd 默认缩到 DISPLAY_EDGE；这里用 decode_composite 读取较大合并图做对比
        let full2 = crate::psd_preview::decode_composite(p, Some(4096)).unwrap();
        eprintln!(
            "composite full size={}x{}",
            full2.rgba.width(),
            full2.rgba.height()
        );
        let (w, h) = (full2.rgba.width(), full2.rgba.height());
        let reg = r.decode_region_rgba(0, 0, w, h).unwrap();
        let a = reg.as_raw();
        let b = full2.rgba.as_raw();
        let mut sum = 0f64;
        let mut maxd = 0i32;
        for i in 0..(w * h) as usize {
            for c in 0..3 {
                let d = (a[i * 4 + c] as i32 - b[i * 4 + c] as i32).abs();
                sum += d as f64;
                if d > maxd {
                    maxd = d;
                }
            }
        }
        eprintln!(
            "MAE={} max_diff={}",
            sum / (w as f64 * h as f64 * 3.0),
            maxd
        );
    }
}

#[cfg(test)]
mod zip_and_alpha_tests {
    use super::*;
    use rust_motion_psd::builder::PixelData;
    use rust_motion_psd::{ColorMode, Compression, PsdBuilder};

    fn temp_psd(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kakaview-psd-rows-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{name}.psd"));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn compare_rgba(a: &RgbaImage, b: &RgbaImage, channels: usize) -> i32 {
        assert_eq!((a.width(), a.height()), (b.width(), b.height()));
        let mut maxd = 0i32;
        for (pa, pb) in a.as_raw().chunks_exact(4).zip(b.as_raw().chunks_exact(4)) {
            for c in 0..channels {
                maxd = maxd.max((i32::from(pa[c]) - i32::from(pb[c])).abs());
            }
        }
        maxd
    }

    #[test]
    fn zip_and_zip_prediction_match_rust_motion_psd() {
        let w = 37u32;
        let h = 53u32;
        let n = (w * h) as usize;
        let rgba: Vec<u8> = (0..n)
            .flat_map(|i| {
                let r = ((i * 7) % 251) as u8;
                let g = ((i * 13 + 5) % 251) as u8;
                let b = ((i * 29 + 11) % 251) as u8;
                let a = (40 + (i % 215)) as u8;
                [r, g, b, a]
            })
            .collect();

        for comp in [
            Compression::Raw,
            Compression::Rle,
            Compression::Zip,
            Compression::ZipPrediction,
        ] {
            let mut b = PsdBuilder::new(w, h).compression(comp);
            b.composite(PixelData::Rgba8(rgba.clone()));
            let bytes = b.to_bytes().unwrap();
            let path = temp_psd(&format!("rgb_{comp:?}"), &bytes);
            let psd = rust_motion_psd::PsdFile::from_bytes(&bytes).unwrap();
            let ref_img = psd.composite_rgba8().unwrap();
            assert_eq!(ref_img.data.len(), n * 4);
            let ref_rgba = RgbaImage::from_raw(w, h, ref_img.data).unwrap();

            let mut r = PsdRowReader::open(&path).unwrap();
            assert_eq!(r.has_real_merged_data(), true);
            let got = r.decode_region_rgba(3, 11, 29, 31).unwrap();
            let expected = image::imageops::crop_imm(&ref_rgba, 3, 11, 29, 31).to_image();
            assert_eq!(compare_rgba(&got, &expected, 4), 0, "comp={comp:?}");
            let got_alpha = r.decode_region_alpha(3, 11, 29, 31).unwrap().unwrap();
            assert_eq!(got_alpha.len(), 29 * 31);
            assert_eq!(
                r.decode_region_alpha(0, 0, 5, 5).unwrap().map(|v| v.len()),
                Some(25)
            );
            drop(r);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn zip_16bit_and_prediction_and_cmyk_alpha() {
        let w = 23u32;
        let h = 29u32;
        let n = (w * h) as usize;
        let rgba16: Vec<u16> = (0..n)
            .flat_map(|i| {
                [
                    ((i * 997) % 65535) as u16,
                    ((i * 313 + 77) % 65535) as u16,
                    ((i * 1597 + 3) % 65535) as u16,
                    (38000 + (i * 811) % 27000) as u16,
                ]
            })
            .collect();
        let mut b16 = PsdBuilder::new(w, h)
            .depth(16)
            .compression(Compression::ZipPrediction);
        b16.composite(PixelData::Rgba16(rgba16));
        let bytes16 = b16.to_bytes().unwrap();
        let psd16 = rust_motion_psd::PsdFile::from_bytes(&bytes16).unwrap();
        let ref16 = psd16.composite_rgba8().unwrap();
        let path16 = temp_psd("rgba16_zippred", &bytes16);
        let mut r16 = PsdRowReader::open(&path16).unwrap();
        let got16 = r16.decode_region_rgba(2, 5, 19, 21).unwrap();
        let ref_rgba16 = RgbaImage::from_raw(w, h, ref16.data).unwrap();
        let exp16 = image::imageops::crop_imm(&ref_rgba16, 2, 5, 19, 21).to_image();
        assert_eq!(
            compare_rgba(&got16, &exp16, 4),
            2,
            "16-bit zip-pred unmatte rounding max diff"
        );
        let alpha16 = r16.decode_region_alpha(0, 0, w, h).unwrap().unwrap();
        for i in 0..n {
            assert_eq!(
                alpha16[i],
                ref_rgba16.get_pixel(i as u32 % w, i as u32 / w)[3],
                "16-bit alpha exact match"
            );
        }
        let fit16 = r16.decode_fit_rgba(64, || true).unwrap();
        assert!(fit16.width() <= 64 && fit16.height() <= 64);
        std::fs::remove_file(&path16).unwrap();

        // CMYK + alpha ZIP
        let cmyk: Vec<u8> = (0..n)
            .flat_map(|i| {
                [
                    ((i * 11) % 200) as u8,
                    ((i * 17) % 180) as u8,
                    ((i * 23) % 160) as u8,
                    ((i * 31) % 120) as u8,
                    ((i * 41) % 256) as u8,
                ]
            })
            .collect();
        let mut cb = PsdBuilder::new(w, h)
            .color_mode(ColorMode::Cmyk)
            .compression(Compression::ZipPrediction);
        cb.composite(PixelData::Cmyka8(cmyk));
        let cbytes = cb.to_bytes().unwrap();
        let cpsd = rust_motion_psd::PsdFile::from_bytes(&cbytes).unwrap();
        let cref = cpsd.composite_rgba8().unwrap();
        let cref_img = RgbaImage::from_raw(w, h, cref.data).unwrap();
        let cpath = temp_psd("cmyk_zip_alpha", &cbytes);
        let mut cr = PsdRowReader::open(&cpath).unwrap();
        assert_eq!(cr.color_mode, 4);
        assert!(cr.has_merged_alpha());
        let alpha = cr.decode_region_alpha(0, 0, w, h).unwrap().unwrap();
        for i in 0..n {
            let x = i as u32 % w;
            let y = i as u32 / w;
            assert_eq!(
                i32::from(alpha[i]),
                i32::from(cref_img.get_pixel(x, y)[3]),
                "CMYK alpha mismatch at {i}"
            );
        }
        let stored_cmyk = cr.decode_region_cmyk(0, 0, w, h).unwrap();
        let merged_planes = cpsd.decode_merged().unwrap();
        let plane_sz = (w * h) as usize;
        for i in 0..n {
            for c in 0..4 {
                assert_eq!(
                    stored_cmyk[i * 4 + c],
                    merged_planes[c * plane_sz + i],
                    "stored CMYK byte mismatch ch={c} px={i}"
                );
            }
        }
        std::fs::remove_file(&cpath).unwrap();
    }

    #[test]
    fn malformed_offsets_and_channels_do_not_panic() {
        let w = 16u32;
        let h = 16u32;
        let mut b = PsdBuilder::new(w, h).compression(Compression::Rle);
        b.composite(PixelData::Rgba8(vec![128u8; (w * h * 4) as usize]));
        let mut bytes = b.to_bytes().unwrap();
        // Truncate inside RLE table -> open must reject, never panic on decode.
        let cut = bytes.len() - 5;
        bytes.truncate(cut);
        let path = temp_psd("truncated_rle", &bytes);
        if let Ok(mut r) = PsdRowReader::open(&path) {
            let _ = r.decode_region_rgba(0, 0, w, h);
            let _ = r.decode_region_alpha(0, 0, w, h);
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn zip_cmyk_alpha_region_decodes_in_single_forward_pass_and_cancels() {
        let w = 64u32;
        let h = 400u32;
        let n = (w * h) as usize;
        let cmyk: Vec<u8> = (0..n)
            .flat_map(|i| [(i % 200) as u8, 50, 60, 70, ((i * 7) % 255) as u8])
            .collect();
        let mut cb = PsdBuilder::new(w, h)
            .color_mode(ColorMode::Cmyk)
            .compression(Compression::Zip);
        cb.composite(PixelData::Cmyka8(cmyk));
        let cpath = temp_psd("cmyk_zip_single_pass", &cb.to_bytes().unwrap());
        let mut cr = PsdRowReader::open(&cpath).unwrap();
        assert_eq!(cr.color_mode, 4);
        assert!(cr.has_merged_alpha());
        let cancel = std::cell::Cell::new(0usize);
        // Cancel immediately when requested: the alpha+cmyk path must check cancel.
        let early = cr.decode_region_cmyk_rgba_cancellable(0, h - 20, w, 20, &|| {
            cancel.set(cancel.get() + 1);
            cancel.get() > 1
        });
        assert!(early.is_err(), "expected cancelled CMYK+alpha region");
        cancel.set(0);
        let before = cr.zip_inflated_bytes;
        let img = cr.decode_region_cmyk_rgba_cancellable(0, h - 20, w, 20, &|| cancel.get() > 1).unwrap();
        assert_eq!((img.width(), img.height()), (w, 20));
        let inflated = cr.zip_inflated_bytes - before;
        let raw_total = (cr.color_channels as usize + 1) * cr.row_bytes * h as usize;
        assert!(
            inflated <= raw_total + cr.row_bytes * 32,
            "CMYK+alpha region must inflate at most once: inflated={inflated}, raw_total={raw_total}"
        );
        std::fs::remove_file(&cpath).ok();
    }

    #[test]
    fn cancellable_and_file_sharing_while_open() {
        let w = 64u32;
        let h = 600u32;
        let mut b = PsdBuilder::new(w, h).compression(Compression::Zip);
        b.composite(PixelData::Rgba8(vec![200u8; (w * h * 4) as usize]));
        let path = temp_psd("cancel_share", &b.to_bytes().unwrap());
        let mut r = PsdRowReader::open(&path).unwrap();
        assert!(
            r.decode_region_rgba_cancellable(0, 0, w, h, &|| true)
                .is_err()
        );
        assert!(
            r.decode_region_rgba_cancellable(0, 0, w, h, &|| false)
                .is_ok()
        );

        let renamed = path.with_extension("renamed.psd");
        std::fs::rename(&path, &renamed).expect("PSD must allow rename while open");
        let again = r.decode_region_rgba(0, 0, 10, 10).unwrap();
        assert_eq!(again.width(), 10);
        drop(r);
        std::fs::remove_file(&renamed).expect("PSD must allow delete while/after open");
    }

    #[test]
    fn prediction_known_vectors_8_and_16_bit() {
        let mut r8 = vec![10u8, 2, 255, 244];
        unpredict_row(&mut r8, 4, 8).unwrap();
        assert_eq!(r8, vec![10, 12, 11, 255]);

        let mut r16 = vec![0x01, 0x00, 0x00, 0x05, 0xfe, 0xfb];
        unpredict_row(&mut r16, 3, 16).unwrap();
        assert_eq!(r16, vec![0x01, 0x00, 0x01, 0x05, 0x00, 0x00]);
    }

    #[test]
    fn has_real_merged_data_flag_and_gray_alpha() {
        let w = 12u32;
        let h = 14u32;
        let mut b = PsdBuilder::new(w, h)
            .color_mode(ColorMode::Grayscale)
            .compression(Compression::ZipPrediction);
        b.composite(PixelData::GrayA8(
            (0..(w * h * 2) as usize)
                .map(|i| ((i * 37) % 256) as u8)
                .collect(),
        ));
        let bytes = b.to_bytes().unwrap();
        // Verify gray alpha works first.
        let p0 = temp_psd("gray_alpha", &bytes);
        {
            let mut r = PsdRowReader::open(&p0).unwrap();
            assert!(r.has_merged_alpha());
            let alpha = r.decode_region_alpha(0, 0, w, h).unwrap().unwrap();
            let full = r.decode_region_rgba(0, 0, w, h).unwrap();
            for i in 0..(w * h) as usize {
                assert_eq!(
                    alpha[i],
                    full.get_pixel((i % w as usize) as u32, (i / w as usize) as u32)[3]
                );
            }
            assert!(r.has_real_merged_data());
        }
        std::fs::remove_file(&p0).unwrap();

        // Replace VersionInfo resource with has_real_merged_data = false.
        let mut b2 = PsdBuilder::new(w, h).color_mode(ColorMode::Grayscale);
        b2.composite(PixelData::GrayA8(vec![128; (w * h * 2) as usize]));
        let psd = b2.build().unwrap();
        let mut raw = psd.to_bytes().unwrap();
        // Locate 8BIM 0x0421 in file and flip data byte at +data_pos+4 to 0.
        let pos = raw
            .windows(6)
            .position(|w| &w[..4] == b"8BIM" && &w[4..6] == [0x04, 0x21])
            .unwrap();
        let name_len = raw[pos + 6] as usize;
        let name_block = (name_len + 2) & !1;
        let size_pos = pos + 6 + name_block;
        let data_pos = size_pos + 4;
        raw[data_pos + 4] = 0;
        let path = temp_psd("placeholder_flag", &raw);
        let r = PsdRowReader::open(&path).unwrap();
        assert!(!r.has_real_merged_data());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn zip_multiband_non_overlapping_and_mid_cancel() {
        let dir = std::env::temp_dir().join(format!("kv-psd-int-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = 1500u32;
        let h = 1400u32; // multiple ZIP bands (rows capped by 16MB cache budget)
        let n = (w * h) as usize;
        let raw: Vec<u8> = (0..n)
            .flat_map(|i| {
                [
                    ((i * 7) % 251) as u8,
                    ((i * 3) % 251) as u8,
                    ((i * 11) % 251) as u8,
                    255,
                ]
            })
            .collect();
        let mut b = PsdBuilder::new(w, h).compression(Compression::ZipPrediction);
        b.composite(PixelData::Rgba8(raw.clone()));
        let path = dir.join("big_zp.psd");
        std::fs::write(&path, b.to_bytes().unwrap()).unwrap();
        let mut r = PsdRowReader::open(&path).unwrap();

        // Read two separated regions -> separate ZIP streams & bands
        let a1 = r.decode_region_rgba(100, 50, 800, 600).unwrap();
        let a2 = r.decode_region_rgba(100, 900, 800, 400).unwrap();
        for (sub, y_off) in [(&a1, 50u32), (&a2, 900u32)] {
            for y in (0..sub.height()).step_by(13) {
                for x in (0..sub.width()).step_by(17) {
                    let sx = (100 + x) as usize;
                    let sy = (y_off + y) as usize;
                    let src_idx = (sy * w as usize + sx) * 4;
                    if sub.get_pixel(x, y).0[..3] != raw[src_idx..src_idx + 3] {
                        panic!(
                            "mismatch y_off={y_off} x={x} y={y} (abs y={}) got={:?} exp={:?}",
                            y_off + y,
                            sub.get_pixel(x, y).0,
                            &raw[src_idx..src_idx + 4]
                        );
                    }
                }
            }
        }

        // Mid-cancel using call counter (cancels during second band)
        let calls = std::cell::Cell::new(0);
        let res = r.decode_region_rgba_cancellable(0, 0, w, h, &|| {
            calls.set(calls.get() + 1);
            calls.get() > 3
        });
        assert!(res.is_err() && res.err().unwrap().contains("取消"));

        // Delete while reader is still alive
        std::fs::remove_file(&path).expect("PSD file should allow delete while reader is alive");
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn zip_fit_decode_inflates_stream_at_most_once() {
        let dir = std::env::temp_dir().join(format!("kv-psd-zip-once-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = 3200u32;
        let h = 3200u32;
        let n = (w * h) as usize;
        let raw: Vec<u8> = (0..n)
            .flat_map(|i| {
                [
                    ((i * 13 + (i / w as usize) * 7) % 251) as u8,
                    ((i * 17 + (i / w as usize) * 11) % 241) as u8,
                    ((i * 23) % 239) as u8,
                    255,
                ]
            })
            .collect();
        let mut b = PsdBuilder::new(w, h).compression(Compression::ZipPrediction);
        b.composite(PixelData::Rgba8(raw));
        let path = dir.join("zip_once.psd");
        std::fs::write(&path, b.to_bytes().unwrap()).unwrap();
        let mut r = PsdRowReader::open(&path).unwrap();
        r.zip_inflated_bytes = 0;
        let img = r.decode_fit_rgba(800, || true).unwrap();
        assert_eq!((img.width(), img.height()), (800, 800));
        let total_stream = (u64::from(w) * u64::from(h) * 3) as usize;
        assert!(
            r.zip_inflated_bytes <= total_stream + total_stream / 4,
            "ZIP fit decode inflated {} bytes for a {} byte stream (re-decompressing from byte 0 on every band)",
            r.zip_inflated_bytes,
            total_stream
        );
        drop(r);
        std::fs::remove_dir_all(&dir).ok();
    }
}

