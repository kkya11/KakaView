use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use image::RgbaImage;

const MAX_IO_BAND_BYTES: u64 = 32 * 1024 * 1024;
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

struct ZipBandCache {
    y0: u32,
    y1: u32,
    offset: u64,
    data: Vec<u8>,
}

struct ZipStream {
    decomp: flate2::Decompress,
    input: Vec<u8>,
    input_base: u64,
    input_filled: usize,
    stream_read: u64,
    out_buf: Vec<u8>,
    stream_pos: u64,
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
    zip_cache: Option<ZipBandCache>,
    zip_stream: Option<ZipStream>,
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
            zip_cache: None,
            zip_stream: None,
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
            for px in out.chunks_exact_mut(4) {
                let k_ink = u32::from(px[3]);
                let c = ((u32::from(px[0]) * k_ink + 127) / 255) as u8;
                let m = ((u32::from(px[1]) * k_ink + 127) / 255) as u8;
                let y = ((u32::from(px[2]) * k_ink + 127) / 255) as u8;
                px[0] = c;
                px[1] = m;
                px[2] = y;
            }
            if self.merged_alpha {
                self.decode_planes_into(
                    &[(usize::from(self.color_channels), 3)],
                    x0,
                    y0,
                    w,
                    h,
                    &mut out,
                    4,
                    cancel,
                )?;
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

    /// 返回原始 alpha 平面覆盖值（0..255，1 字节/像素，长度 `w*h`，行主序，未做反预乘或反白底 matte）。
    /// 无合并 alpha 时返回 `Ok(None)`。
    pub fn decode_region_alpha(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        if !self.merged_alpha {
            return Ok(None);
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
            &|| false,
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

    fn decode_rgba_or_cmyk_band(
        &mut self,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        if self.color_mode == 4 {
            let cmyk = self.decode_region_cmyk_cancellable(x0, y0, w, h, cancel)?;
            let n = (w as usize) * (h as usize);
            let mut raw = vec![0u8; n * 4];
            crate::color_mgmt::psd_stored_cmyk_to_rgba(
                &cmyk,
                &mut raw,
                n,
                self.icc_profile.as_deref(),
            )?;
            if self.merged_alpha {
                self.check_rect(x0, y0, w, h)?;
                let mut alpha = vec![0u8; n];
                self.decode_planes_into(
                    &[(usize::from(self.color_channels), 0)],
                    x0,
                    y0,
                    w,
                    h,
                    &mut alpha,
                    1,
                    cancel,
                )?;
                for (px, a) in raw.chunks_exact_mut(4).zip(alpha.into_iter()) {
                    px[3] = a;
                }
            }
            RgbaImage::from_raw(w, h, raw).ok_or_else(|| "CMYK 底图输出尺寸不匹配".into())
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

    /// `decode_fit_rgba` 的别名，便于需要 `decode_scaled` 命名的调用方使用。
    pub fn decode_scaled(
        &mut self,
        max_edge: u32,
        is_wanted: impl Fn() -> bool,
    ) -> Result<RgbaImage, String> {
        self.decode_fit_rgba(max_edge, is_wanted)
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
        let cache_planes = match self.mode {
            CompressionMode::Zip { .. } => self.channels as usize,
            _ => plane_count.max(1),
        };
        let max_bytes = match self.mode {
            CompressionMode::Zip { .. } => 16 * 1024 * 1024u64,
            _ => MAX_IO_BAND_BYTES,
        };
        let by_mem = (max_bytes / (cache_planes as u64 * rb as u64)).max(1) as u32;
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
        if !matches!(self.mode, CompressionMode::Zip { .. }) {
            let required_rows = self.channels as usize * self.height as usize + 1;
            if self.row_offsets.len() < required_rows {
                return Err("PSD 行偏移表不完整".into());
            }
        }

        let mut band_y = y0;
        let end_y = y0 + h;
        while band_y < end_y {
            if cancel() {
                return Err("已取消".into());
            }
            let band_end_y = band_y + self.band_row_count(band_y, end_y, targets.len());
            match self.mode {
                CompressionMode::Zip {
                    offset,
                    length,
                    prediction,
                } => {
                    self.read_zip_band(offset, length, band_y, band_end_y, prediction, cancel)?;
                    if let Some(cache) = &self.zip_cache {
                        let rows = (band_end_y - band_y) as usize;
                        for &(plane, dst_off) in targets {
                            for r in 0..rows {
                                let src_start = (plane * rows + r) * self.row_bytes;
                                let row = &cache.data[src_start..src_start + self.row_bytes];
                                let out_base =
                                    (r + (band_y - y0) as usize) * (w as usize) * dst_stride
                                        + dst_off;
                                write_samples_u8(
                                    row,
                                    x0 as usize,
                                    w as usize,
                                    self.depth,
                                    &mut dst[out_base..],
                                    dst_stride,
                                )?;
                            }
                        }
                    }
                }
                mode => {
                    let is_rle = matches!(mode, CompressionMode::Rle);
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
                }
            }
            band_y = band_end_y;
        }
        Ok(())
    }

    fn read_zip_band(
        &mut self,
        offset: u64,
        length: u64,
        band_y: u32,
        band_end_y: u32,
        prediction: bool,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if let Some(cache) = &self.zip_cache {
            if cache.y0 == band_y && cache.y1 == band_end_y && cache.offset == offset {
                return Ok(());
            }
        }
        let rows = (band_end_y - band_y) as usize;
        let rb = self.row_bytes;
        let h_usize = self.height as usize;
        let channels = self.channels as usize;
        let cache_bytes = channels
            .checked_mul(rows)
            .and_then(|v| v.checked_mul(rb))
            .ok_or_else(|| "ZIP 行缓存大小溢出".to_string())?;
        let mut cache_data = Vec::new();
        cache_data
            .try_reserve_exact(cache_bytes)
            .map_err(|_| "ZIP 行缓存分配失败".to_string())?;
        cache_data.resize(cache_bytes, 0);

        let plane_target = |p: usize| -> (u64, u64) {
            let start = (p * h_usize + band_y as usize) as u64 * rb as u64;
            let end = (p * h_usize + band_end_y as usize) as u64 * rb as u64;
            (start, end)
        };
        let total_needed =
            ((channels as u64 - 1) * h_usize as u64 + band_end_y as u64) * (rb as u64);
        let min_needed = u64::from(band_y) * rb as u64;

        let continue_stream = self
            .zip_stream
            .as_ref()
            .is_some_and(|zs| zs.stream_pos <= min_needed);
        if !continue_stream || self.zip_stream.is_none() {
            self.file
                .seek(SeekFrom::Start(offset))
                .map_err(|e| format!("Seek ZIP 流失败：{e}"))?;
            self.zip_stream = Some(ZipStream {
                decomp: flate2::Decompress::new(true),
                input: vec![0u8; 64 * 1024],
                input_base: 0,
                input_filled: 0,
                stream_read: 0,
                out_buf: vec![0u8; 256 * 1024],
                stream_pos: 0,
            });
        }
        let mut zs = self.zip_stream.take().unwrap();

        let result = (|| -> Result<(), String> {
            loop {
                if cancel() {
                    return Err("已取消".into());
                }
                if zs.stream_pos >= total_needed {
                    break;
                }
                let in_pos = (zs.decomp.total_in().saturating_sub(zs.input_base)) as usize;
                if in_pos >= zs.input_filled {
                    if zs.stream_read >= length {
                        return Err("PSD ZIP 合并图流提前结束".into());
                    }
                    let want = ((length - zs.stream_read).min(zs.input.len() as u64)) as usize;
                    self.file
                        .seek(SeekFrom::Start(offset + zs.stream_read))
                        .map_err(|e| format!("Seek ZIP 流失败：{e}"))?;
                    self.file
                        .read_exact(&mut zs.input[..want])
                        .map_err(|e| format!("读取 ZIP 合并图数据失败：{e}"))?;
                    zs.stream_read += want as u64;
                    zs.input_base = zs.decomp.total_in();
                    zs.input_filled = want;
                }
                let start_idx = (zs.decomp.total_in().saturating_sub(zs.input_base)) as usize;
                let before_in = zs.decomp.total_in();
                let before_out = zs.decomp.total_out();
                let status = zs
                    .decomp
                    .decompress(
                        &zs.input[start_idx..zs.input_filled],
                        &mut zs.out_buf,
                        flate2::FlushDecompress::None,
                    )
                    .map_err(|e| format!("PSD ZIP 解压失败：{e}"))?;
                let produced = (zs.decomp.total_out().saturating_sub(before_out)) as usize;
                if produced > 0 {
                    let chunk_start = zs.stream_pos;
                    let chunk_end = chunk_start + produced as u64;
                    for p in 0..channels {
                        let (t0, t1) = plane_target(p);
                        let ov0 = chunk_start.max(t0);
                        let ov1 = chunk_end.min(t1);
                        if ov0 < ov1 {
                            let dst_start = p * rows * rb + (ov0 - t0) as usize;
                            let n = (ov1 - ov0) as usize;
                            let src_start = (ov0 - chunk_start) as usize;
                            cache_data[dst_start..dst_start + n]
                                .copy_from_slice(&zs.out_buf[src_start..src_start + n]);
                        }
                    }
                    zs.stream_pos = chunk_end;
                }
                if status == flate2::Status::StreamEnd {
                    if zs.stream_pos < total_needed {
                        return Err("PSD ZIP 合并图解压字节数不足".into());
                    }
                    break;
                }
                if before_in == zs.decomp.total_in() && produced == 0 {
                    if start_idx < zs.input_filled || zs.stream_pos >= total_needed {
                        return Err("PSD ZIP 解压停滞".into());
                    }
                }
            }

            if prediction {
                let w_px = self.width as usize;
                for row in cache_data.chunks_exact_mut(rb) {
                    unpredict_row(row, w_px, self.depth)?;
                }
            }
            Ok(())
        })();
        self.zip_stream = Some(zs);
        result?;

        self.zip_cache = Some(ZipBandCache {
            y0: band_y,
            y1: band_end_y,
            offset,
            data: cache_data,
        });
        Ok(())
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

fn be_i16(b: &[u8]) -> i16 {
    i16::from_be_bytes([b[0], b[1]])
}

fn be_i32(b: &[u8]) -> i32 {
    i32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u32_r<R: Read>(r: &mut R) -> Result<u32, String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(|e| e.to_string())?;
    Ok(be_u32(&b))
}

fn read_u64_r<R: Read>(r: &mut R) -> Result<u64, String> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).map_err(|e| e.to_string())?;
    Ok(u64::from_be_bytes(b))
}

fn read_len_r<R: Read>(r: &mut R, sz: u64) -> Result<u64, String> {
    if sz == 8 {
        read_u64_r(r)
    } else {
        read_u32_r(r).map(u64::from)
    }
}

struct Rec {
    idx: usize,
    name: String,
    section: u32,
    visible: bool,
    opacity: u8,
    has_pixels: bool,
}

/// 把自底向上存储的图层记录（lsct：0 普通层，1 展开组，2 收起组，3 组底分隔符）还原成组树，
/// 再按 Photoshop 面板顺序（顶层在前）展开为扁平列表，组节点本身也会出现在列表中。
/// 返回 `(真实像素图层数, 扁平条目列表)`；像素图层的 `visible` 已叠加祖先组的可见性。
fn flatten_psd_layer_recs(recs: &[Rec]) -> (usize, Vec<crate::decode::PsdLayerInfo>) {
    let real_layers = recs
        .iter()
        .filter(|r| r.section == 0 && r.has_pixels)
        .count();

    struct Node {
        rec_idx: Option<usize>,
        children: Vec<usize>,
    }
    let mut arena: Vec<Node> = vec![Node {
        rec_idx: None,
        children: Vec::new(),
    }];
    // 栈里存的是“正在收集子节点的容器”下标：分隔符(3)开新容器，文件夹(1/2)关闭容器并包成组节点。
    let mut st: Vec<usize> = vec![0];
    for (i, r) in recs.iter().enumerate() {
        match r.section {
            3 => {
                let fi = arena.len();
                arena.push(Node {
                    rec_idx: None,
                    children: Vec::new(),
                });
                st.push(fi);
            }
            1 | 2 => {
                let children = if st.len() > 1 {
                    if let Some(fi) = st.pop() {
                        std::mem::take(&mut arena[fi].children)
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                let gi = arena.len();
                arena.push(Node {
                    rec_idx: Some(i),
                    children,
                });
                let parent = st.last().copied().unwrap_or(0);
                arena[parent].children.push(gi);
            }
            _ => {
                let ni = arena.len();
                arena.push(Node {
                    rec_idx: Some(i),
                    children: Vec::new(),
                });
                let parent = st.last().copied().unwrap_or(0);
                arena[parent].children.push(ni);
            }
        }
    }
    while st.len() > 1 {
        if let Some(fi) = st.pop() {
            let ch = std::mem::take(&mut arena[fi].children);
            if let Some(&parent) = st.last() {
                arena[parent].children.extend(ch);
            }
        }
    }

    let mut out = Vec::new();
    fn walk(
        arena: &[Node],
        ni: usize,
        depth: usize,
        parent_visible: bool,
        recs: &[Rec],
        out: &mut Vec<crate::decode::PsdLayerInfo>,
    ) {
        if depth >= 64 {
            return;
        }
        for &ci in arena[ni].children.iter().rev() {
            let Some(ri) = arena[ci].rec_idx else {
                continue;
            };
            let r = &recs[ri];
            if r.section == 1 || r.section == 2 {
                let eff_vis = parent_visible && r.visible;
                let start = out.len();
                walk(arena, ci, depth + 1, eff_vis, recs, out);
                if out.len() > start {
                    out.insert(
                        start,
                        crate::decode::PsdLayerInfo {
                            index: r.idx,
                            name: r.name.clone(),
                            depth,
                            visible: eff_vis,
                            opacity: r.opacity,
                            is_group: true,
                            collapsed_by_default: r.section == 2,
                        },
                    );
                }
            } else if r.section == 0 && r.has_pixels {
                out.push(crate::decode::PsdLayerInfo {
                    index: r.idx,
                    name: r.name.clone(),
                    depth,
                    visible: parent_visible && r.visible,
                    opacity: r.opacity,
                    is_group: false,
                    collapsed_by_default: false,
                });
            }
        }
    }
    walk(&arena, 0, 0, true, recs, &mut out);
    (real_layers, out)
}

/// 只读取 PSD/PSB 的文件头元数据与图层目录（跳过所有通道像素数据），供 UI 图层列表与信息栏使用。
pub fn read_psd_meta_and_layers(
    path: &Path,
) -> Result<(crate::decode::FileMeta, Vec<crate::decode::PsdLayerInfo>), String> {
    use crate::decode::FileMeta;
    let mut file = File::open(path).map_err(|e| format!("无法打开 PSD：{e}"))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("无法读取大小：{e}"))?
        .len();
    let header = read_array::<26, _>(&mut file).map_err(|e| format!("读取文件头失败：{e}"))?;
    if &header[..4] != b"8BPS" {
        return Err("PSD 签名无效".into());
    }
    let version = be_u16(&header[4..6]);
    let len_size = match version {
        1 => 4u64,
        2 => 8u64,
        _ => return Err("PSD 版本不支持".into()),
    };
    let channels = be_u16(&header[12..14]);
    let height = be_u32(&header[14..18]);
    let width = be_u32(&header[18..22]);
    let depth = be_u16(&header[22..24]);
    let mode_u16 = be_u16(&header[24..26]);
    let color_mode = rust_motion_psd::ColorMode::from_u16(mode_u16);

    let cmd_len = u64::from(read_u32_r(&mut file)?);
    file.seek(SeekFrom::Start(26 + 4 + cmd_len))
        .map_err(|e| e.to_string())?;

    let res_len = u64::from(read_u32_r(&mut file)?);
    let mut pos = file.stream_position().map_err(|e| e.to_string())?;
    let res_end = pos.checked_add(res_len).ok_or("资源区溢出")?;
    if res_end > file_size {
        return Err("资源区超出文件范围".into());
    }
    let mut dpi_str = String::new();
    let mut icc_present = false;
    while pos + 12 <= res_end {
        file.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let head = read_array::<7, _>(&mut file).map_err(|e| e.to_string())?;
        if &head[..4] != b"8BIM" && &head[..4] != b"8B64" {
            break;
        }
        let id = be_u16(&head[4..6]);
        let name_block = (u64::from(head[6]) + 2) & !1u64;
        let size_pos = pos + 6 + name_block;
        let data_pos = size_pos + 4;
        file.seek(SeekFrom::Start(size_pos))
            .map_err(|e| e.to_string())?;
        let data_len = u64::from(read_u32_r(&mut file)?);
        let next = data_pos + ((data_len + 1) & !1u64);
        if next > res_end {
            break;
        }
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
        }
        pos = next;
    }
    file.seek(SeekFrom::Start(res_end))
        .map_err(|e| e.to_string())?;

    let section_len = read_section_length(&mut file, len_size)?;
    let section_start = res_end + len_size;
    let section_end = section_start + section_len;
    if section_end > file_size {
        return Err("Layer/Mask 区超出文件".into());
    }

    let mut recs: Vec<Rec> = Vec::new();

    if section_len >= len_size + 2 {
        file.seek(SeekFrom::Start(section_start))
            .map_err(|e| e.to_string())?;
        let info_len = read_section_length(&mut file, len_size)?;
        let info_end = section_start + len_size + info_len;
        if info_len >= 2 && info_end <= section_end {
            let mut cur = section_start + len_size;
            let count_raw = be_i16(&read_array::<2, _>(&mut file).map_err(|e| e.to_string())?);
            cur += 2;
            let count = count_raw.unsigned_abs() as usize;
            for idx in 0..count {
                if cur + 18 > info_end {
                    break;
                }
                file.seek(SeekFrom::Start(cur)).map_err(|e| e.to_string())?;
                let rh = read_array::<18, _>(&mut file).map_err(|e| e.to_string())?;
                let top = be_i32(&rh[0..4]);
                let left = be_i32(&rh[4..8]);
                let bottom = be_i32(&rh[8..12]);
                let right = be_i32(&rh[12..16]);
                let nch = usize::from(be_u16(&rh[16..18]));
                if nch > 56 {
                    return Err("图层通道数异常".into());
                }
                cur += 18;
                let mut has_any_len = false;
                for _ in 0..nch {
                    if cur + 2 + len_size > info_end {
                        return Err("图层通道记录越界".into());
                    }
                    file.seek(SeekFrom::Start(cur)).map_err(|e| e.to_string())?;
                    let id = be_i16(&read_array::<2, _>(&mut file).map_err(|e| e.to_string())?);
                    cur += 2;
                    let clen = read_len_r(&mut file, if version == 2 { 8 } else { 4 })?;
                    if id >= 0 && clen > 0 {
                        has_any_len = true;
                    }
                    cur += if version == 2 { 8 } else { 4 };
                }
                if cur + 16 > info_end {
                    return Err("图层记录尾部越界".into());
                }
                file.seek(SeekFrom::Start(cur)).map_err(|e| e.to_string())?;
                let tail = read_array::<16, _>(&mut file).map_err(|e| e.to_string())?;
                if &tail[0..4] != b"8BIM" {
                    return Err("图层混合签名无效".into());
                }
                let opacity = tail[8];
                let flags = tail[10];
                let extra_len = u64::from(be_u32(&tail[12..16]));
                let extra_start = cur + 16;
                let extra_end = (extra_start + extra_len).min(info_end);
                let has_px = right > left && bottom > top && has_any_len;

                let mut name_pas = String::new();
                let mut name_uni: Option<String> = None;
                let mut section: u32 = 0;
                if extra_len >= 8 && extra_start + 8 <= extra_end {
                    file.seek(SeekFrom::Start(extra_start))
                        .map_err(|e| e.to_string())?;
                    let mlen = u64::from(read_u32_r(&mut file)?);
                    let after_mask = extra_start + 4 + ((mlen + 1) & !1);
                    if after_mask + 4 <= extra_end {
                        file.seek(SeekFrom::Start(after_mask))
                            .map_err(|e| e.to_string())?;
                        let blen = u64::from(read_u32_r(&mut file)?);
                        let tag_start = after_mask + 4 + blen;
                        if tag_start < extra_end {
                            file.seek(SeekFrom::Start(tag_start))
                                .map_err(|e| e.to_string())?;
                            let p_len = u64::from(
                                read_array::<1, _>(&mut file).map_err(|e| e.to_string())?[0],
                            );
                            if p_len > 0 && tag_start + 1 + p_len <= extra_end {
                                let nb = read_exact_vec(&mut file, p_len as usize)
                                    .map_err(|e| e.to_string())?;
                                name_pas = String::from_utf8_lossy(&nb).into_owned();
                            }
                            let padded = (p_len + 4) & !3;
                            let mut tp = tag_start + padded;
                            while tp + 12 <= extra_end {
                                file.seek(SeekFrom::Start(tp)).map_err(|e| e.to_string())?;
                                let th =
                                    read_array::<12, _>(&mut file).map_err(|e| e.to_string())?;
                                if &th[0..4] != b"8BIM" && &th[0..4] != b"8B64" {
                                    break;
                                }
                                let key = [th[4], th[5], th[6], th[7]];
                                let tlen = u64::from(be_u32(&th[8..12]));
                                let dpos = tp + 12;
                                if dpos + tlen > extra_end || tlen > 4 * 1024 * 1024 {
                                    break;
                                }
                                if &key == b"luni" && tlen >= 4 {
                                    file.seek(SeekFrom::Start(dpos))
                                        .map_err(|e| e.to_string())?;
                                    let n = read_u32_r(&mut file)? as u64;
                                    if n > 0 && n <= 4096 && 4 + n * 2 <= tlen {
                                        let raw = read_exact_vec(&mut file, (n * 2) as usize)
                                            .map_err(|e| e.to_string())?;
                                        let u16s: Vec<u16> =
                                            raw.chunks_exact(2).map(|c| be_u16(c)).collect();
                                        name_uni = String::from_utf16(&u16s).ok();
                                    }
                                } else if (&key == b"lsct" || &key == b"lsdk") && tlen >= 4 {
                                    file.seek(SeekFrom::Start(dpos))
                                        .map_err(|e| e.to_string())?;
                                    section = read_u32_r(&mut file)?;
                                }
                                tp = dpos + ((tlen + 1) & !1);
                            }
                        }
                    }
                }
                let name = name_uni
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(name_pas);
                recs.push(Rec {
                    idx,
                    name,
                    section,
                    visible: flags & 2 == 0,
                    opacity,
                    has_pixels: has_px,
                });
                cur = extra_start + extra_len;
            }
        }
    }

    let (real_layers, out) = flatten_psd_layer_recs(&recs);

    let meta = FileMeta {
        width,
        height,
        page_count: 1,
        color_mode: crate::decode::color_mode_name(color_mode).to_string(),
        bit_depth: format!("{depth} 位/通道"),
        dpi: dpi_str,
        layer_count: real_layers,
        channels,
        icc_present,
        extra: String::new(),
    };
    Ok((meta, out))
}

#[cfg(test)]
mod meta_layer_tests {
    use super::*;
    #[test]
    #[ignore = "manual local benchmark"]
    fn read_222_psd_meta_layers() {
        // 手动验证：设置 KV_TEST_PSD 指向真实 PSD 文件后运行。
        let Ok(p_env) = std::env::var("KV_TEST_PSD") else {
            return;
        };
        let p = Path::new(&p_env);
        if p.exists() {
            let t = std::time::Instant::now();
            let (meta, layers) = read_psd_meta_and_layers(p).unwrap();
            eprintln!(
                "PSD meta read in {:.1}ms: {}x{} layers={} list={:?}",
                t.elapsed().as_secs_f64() * 1000.0,
                meta.width,
                meta.height,
                meta.layer_count,
                layers.len()
            );
            assert!(meta.width > 0 && meta.height > 0);
            let full = crate::decode::decode_psd(p, true).unwrap();
            assert_eq!(
                meta.layer_count, full.meta.layer_count,
                "layer_count mismatch"
            );
            assert_eq!(layers.len(), full.layers.len(), "layer list len mismatch");
            for (a, b) in layers.iter().zip(full.layers.iter()) {
                assert_eq!(
                    (
                        a.index,
                        &a.name,
                        a.depth,
                        a.is_group,
                        a.visible,
                        a.opacity,
                        a.collapsed_by_default
                    ),
                    (
                        b.index,
                        &b.name,
                        b.depth,
                        b.is_group,
                        b.visible,
                        b.opacity,
                        b.collapsed_by_default
                    ),
                    "layer entry mismatch"
                );
            }
        }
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
        let full = crate::decode::decode_psd(p, false).unwrap();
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
        // decode_psd(false) 默认按 THUMB_EDGE 缩略；这里用 decode_composite 读取较大合并图做对比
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
}

#[cfg(test)]
pub(crate) mod psd_group_fixture {
    use rust_motion_psd::{Compression, GroupSpec, LayerSpec, PixelData, PsdBuilder};
    use std::path::PathBuf;

    fn solid_vec(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let n = (w as usize) * (h as usize);
        let mut v = Vec::with_capacity(n * 4);
        for _ in 0..n {
            v.extend_from_slice(&rgba);
        }
        v
    }

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> PixelData {
        PixelData::Rgba8(solid_vec(w, h, rgba))
    }

    pub(crate) fn build_group_psd_bytes() -> Vec<u8> {
        let mut b = PsdBuilder::new(64, 64).compression(Compression::Rle);
        b.push_layer(LayerSpec::new(
            "BottomLayer",
            0,
            0,
            64,
            64,
            solid(64, 64, [255, 0, 255, 255]),
        ));
        let mut hg = GroupSpec::new("隐藏组");
        hg.visible = false;
        hg.open = false;
        b.begin_group(hg);
        b.push_layer(LayerSpec::new(
            "InsideHidden",
            16,
            16,
            16,
            16,
            solid(16, 16, [255, 255, 0, 255]),
        ));
        b.end_group().unwrap();
        let mut ga = GroupSpec::new("配色方案A");
        ga.open = true;
        ga.opacity = 200;
        b.begin_group(ga);
        let mut ah = LayerSpec::new("A_hidden", 32, 32, 16, 16, solid(16, 16, [255, 255, 255, 255]));
        ah.visible = false;
        b.push_layer(ah);
        let mut sb = GroupSpec::new("子方案B");
        sb.open = false;
        sb.opacity = 128;
        b.begin_group(sb);
        b.push_layer(LayerSpec::new(
            "B_only",
            16,
            0,
            16,
            16,
            solid(16, 16, [0, 0, 255, 255]),
        ));
        b.end_group().unwrap();
        b.push_layer(LayerSpec::new(
            "A_top",
            0,
            16,
            16,
            16,
            solid(16, 16, [255, 0, 0, 255]),
        ));
        b.end_group().unwrap();
        b.push_layer(LayerSpec::new(
            "TopLayer",
            0,
            0,
            16,
            16,
            solid(16, 16, [0, 255, 0, 255]),
        ));
        b.composite(PixelData::Rgba8(solid_vec(64, 64, [128, 128, 128, 255])));
        b.to_bytes().unwrap()
    }

    pub(crate) fn write_group_psd(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!(
            "kakaview-psd-grp-{tag}-{}-{nanos}.psd",
            std::process::id()
        ));
        std::fs::write(&p, build_group_psd_bytes()).unwrap();
        p
    }

    /// 期望的顶层在前扁平列表：(index, name, depth, is_group, visible, opacity, collapsed_by_default)
    pub(crate) fn expected_tuples() -> Vec<(usize, String, usize, bool, bool, u8, bool)> {
        [
            (11, "TopLayer", 0, false, true, 255, false),
            (10, "配色方案A", 0, true, true, 200, false),
            (9, "A_top", 1, false, true, 255, false),
            (8, "子方案B", 1, true, true, 128, true),
            (7, "B_only", 2, false, true, 255, false),
            (5, "A_hidden", 1, false, false, 255, false),
            (3, "隐藏组", 0, true, false, 255, true),
            (2, "InsideHidden", 1, false, false, 255, false),
            (0, "BottomLayer", 0, false, true, 255, false),
        ]
        .into_iter()
        .map(|(i, n, d, g, v, o, c)| (i, n.to_string(), d, g, v, o, c))
        .collect()
    }
}

#[cfg(test)]
mod psd_group_tests {
    use super::*;

    fn rec(idx: usize, section: u32, vis: bool, has_px: bool) -> Rec {
        Rec {
            idx,
            name: format!("n{idx}"),
            section,
            visible: vis,
            opacity: 255,
            has_pixels: has_px,
        }
    }

    #[test]
    fn flatten_recs_builds_nested_groups_in_ps_panel_order() {
        // 文件顺序自底向上：divG1, Lbottom, divSub, Lsub, folderSub, LtopInG1, folderG1, LaboveG1
        let recs = vec![
            rec(0, 3, true, false),
            rec(1, 0, true, true),
            rec(2, 3, true, false),
            rec(3, 0, true, true),
            rec(4, 2, true, false),
            rec(5, 0, false, true),
            rec(6, 1, true, false),
            rec(7, 0, true, true),
        ];
        let (real_layers, out) = flatten_psd_layer_recs(&recs);
        assert_eq!(real_layers, 4);
        let summary: Vec<_> = out
            .iter()
            .map(|l| (l.index, l.depth, l.is_group, l.visible, l.collapsed_by_default))
            .collect();
        assert_eq!(
            summary,
            vec![
                (7, 0, false, true, false),
                (6, 0, true, true, false),
                (5, 1, false, false, false),
                (4, 1, true, true, true),
                (3, 2, false, true, false),
                (1, 1, false, true, false),
            ]
        );
    }

    #[test]
    fn flatten_recs_propagates_hidden_parent_and_skips_empty_groups() {
        // 隐藏组内含可见子层；空组只有 divider + folder，不应出现在列表中
        let recs = vec![
            rec(0, 3, true, false),
            rec(1, 0, true, true),
            rec(2, 2, false, false),
            rec(3, 3, true, false),
            rec(4, 2, true, false),
            rec(5, 0, true, true),
        ];
        let (real_layers, out) = flatten_psd_layer_recs(&recs);
        assert_eq!(real_layers, 2);
        let summary: Vec<_> = out
            .iter()
            .map(|l| (l.index, l.depth, l.is_group, l.visible, l.collapsed_by_default))
            .collect();
        assert_eq!(
            summary,
            vec![(5, 0, false, true, false), (2, 0, true, false, true), (1, 1, false, false, false)]
        );
    }

    #[test]
    fn flatten_recs_tolerates_unclosed_and_missing_dividers() {
        let unclosed = vec![
            rec(0, 3, true, false),
            rec(1, 0, true, true),
            rec(2, 0, true, true),
        ];
        let (_, out) = flatten_psd_layer_recs(&unclosed);
        let indices: Vec<usize> = out.iter().map(|l| l.index).collect();
        assert_eq!(indices, vec![2, 1]);

        let orphan_folder = vec![
            rec(0, 2, true, false),
            rec(1, 0, true, true),
        ];
        let (_, out) = flatten_psd_layer_recs(&orphan_folder);
        let indices: Vec<usize> = out.iter().map(|l| l.index).collect();
        assert_eq!(indices, vec![1]);
    }

    #[test]
    fn read_psd_meta_and_layers_matches_expected_groups_from_file() {
        let path = psd_group_fixture::write_group_psd("meta");
        let (meta, layers) = read_psd_meta_and_layers(&path).unwrap();
        assert_eq!((meta.width, meta.height), (64, 64));
        assert_eq!(meta.layer_count, 6);
        let got: Vec<_> = layers
            .iter()
            .map(|l| {
                (
                    l.index,
                    l.name.clone(),
                    l.depth,
                    l.is_group,
                    l.visible,
                    l.opacity,
                    l.collapsed_by_default,
                )
            })
            .collect();
        assert_eq!(got, psd_group_fixture::expected_tuples());
        let _ = std::fs::remove_file(&path);
    }
}
