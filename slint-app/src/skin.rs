//! 皮肤图处理：解码 PNG、判定模型（classic / slim）。
//!
//! 尺寸约定（社区通行）：64×64 与 64×32 两种。模型判定只看右臂背面：
//! 右臂区在 x=40..55，classic 每面 4px 排满；slim 每面只画 3px，右臂最右两列
//! （x=54/55）会空出来，所以那两列是否透明就是最可靠的判据。

use png::Transformations;
use std::io::Read;
use std::path::Path;

/// 皮肤尺寸上限：只接受远大于标准皮肤的小图，拒绝解压炸弹式超大尺寸。
pub(crate) const MAX_SKIN_DIMENSION: u32 = 1024;
/// 皮肤 PNG 输入字节上限（Minecraft 皮肤实际只有几 KB，兼顾高清皮肤）。
pub(crate) const MAX_SKIN_BYTES: usize = crate::auth::MAX_SKIN_BYTES;
/// 皮肤解码内存上限：1024×1024 16 位 RGBA 展开前约 8 MiB，留足余量并限制峰值内存。
const MAX_SKIN_DECODE_BYTES: usize = 16 * 1024 * 1024;

/// 资源与模组图标解码的统一上限（兼顾正常高清图标，限制输入体积、宽高与解码内存）。
pub(crate) const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_ICON_DIMENSION: u32 = 2048;
pub(crate) const MAX_ICON_ALLOC_BYTES: u64 = 32 * 1024 * 1024;

/// 按字节上限读取本地文件，拒绝超过上限的输入。
pub(crate) fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("读取文件失败：{e}"))?;
    if file.metadata().is_ok_and(|m| m.len() > max_bytes as u64) {
        return Err("文件过大，已拒绝".into());
    }
    let mut buf = Vec::new();
    let cap = (max_bytes as u64).saturating_add(1);
    file.take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取文件失败：{e}"))?;
    if buf.len() > max_bytes {
        return Err("文件过大，已拒绝".into());
    }
    Ok(buf)
}

/// 读取本地皮肤 PNG 字节并强制输入字节上限。
pub(crate) fn read_skin_file(path: &Path) -> Result<Vec<u8>, String> {
    read_file_bounded(path, MAX_SKIN_BYTES).map_err(|e| {
        if e.contains("过大") {
            "皮肤 PNG 过大，已拒绝".into()
        } else {
            e
        }
    })
}

/// 按输入字节、宽高与解码内存上限解码图片（PNG/JPEG/WebP），在分配像素缓冲前先校验尺寸。
#[allow(clippy::field_reassign_with_default)]
pub(crate) fn decode_image_bounded(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
    max_bytes: usize,
    max_dim: u32,
    max_alloc: u64,
) -> Option<image::DynamicImage> {
    if bytes.is_empty() || bytes.len() > max_bytes || max_dim == 0 || max_alloc == 0 {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_dim);
    limits.max_image_height = Some(max_dim);
    limits.max_alloc = Some(max_alloc);

    let detected = match format {
        Some(fmt) => fmt,
        None => image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?
            .format()?,
    };
    let mut dim_reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), detected);
    dim_reader.limits(limits.clone());
    let (w, h) = dim_reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || w > max_dim || h > max_dim {
        return None;
    }
    let rgba_bytes = (w as u64).checked_mul(h as u64)?.checked_mul(4)?;
    if rgba_bytes > max_alloc {
        return None;
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), detected);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    if img.width() == 0 || img.height() == 0 || img.width() > max_dim || img.height() > max_dim {
        return None;
    }
    Some(img)
}

pub struct Skin {
    pub width: u32,
    pub height: u32,
    /// RGBA8，行优先
    pub rgba: Vec<u8>,
}

/// 渲染结果（2D 拼图或 3D 立体图都走这个结构）
pub struct Preview {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Skin {
    /// 从本地文件受限读取并解码皮肤 PNG
    pub fn decode_file(path: &Path) -> Result<Self, String> {
        let bytes = read_skin_file(path)?;
        Self::decode(&bytes)
    }

    /// 解码任意 PNG 皮肤：调色板、灰度、16 位都会先展开成 8 位 RGBA
    #[allow(clippy::field_reassign_with_default)]
    pub fn decode(png: &[u8]) -> Result<Self, String> {
        if png.is_empty() {
            return Err("皮肤 PNG 文件为空".into());
        }
        if png.len() > MAX_SKIN_BYTES {
            return Err("皮肤 PNG 过大，已拒绝".into());
        }
        if !crate::auth::is_png_signature(png) {
            return Err("这个文件不是有效的 PNG".into());
        }
        let mut limits = png::Limits::default();
        limits.bytes = MAX_SKIN_DECODE_BYTES;
        let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), limits);
        decoder.set_transformations(
            Transformations::EXPAND | Transformations::STRIP_16 | Transformations::ALPHA,
        );
        let mut reader = decoder
            .read_info()
            .map_err(|_| "这个文件不是有效的 PNG".to_string())?;
        let (width, height) = {
            let info = reader.info();
            (info.width, info.height)
        };
        if width == 0 || height == 0 || width > MAX_SKIN_DIMENSION || height > MAX_SKIN_DIMENSION {
            return Err(format!("皮肤 PNG 尺寸过大或无效（{width}×{height}）"));
        }
        let out_size = reader.output_buffer_size();
        if out_size == 0 || out_size > MAX_SKIN_DECODE_BYTES {
            return Err(format!("皮肤 PNG 解码内存超限（{width}×{height}）"));
        }
        let mut buf = vec![0u8; out_size];
        let frame = reader
            .next_frame(&mut buf)
            .map_err(|e| format!("读取皮肤像素失败：{e}"))?;
        if frame.bit_depth != png::BitDepth::Eight {
            return Err("皮肤 PNG 位深度不受支持".into());
        }
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 || w > MAX_SKIN_DIMENSION || h > MAX_SKIN_DIMENSION {
            return Err(format!("皮肤 PNG 尺寸过大或无效（{w}×{h}）"));
        }
        let channels = match frame.color_type {
            png::ColorType::Rgba => 4,
            png::ColorType::Rgb => 3,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Grayscale => 1,
            // EXPAND 后理论上不会再出现 Indexed
            png::ColorType::Indexed => return Err("皮肤 PNG 的调色板解不开，换一张试试".into()),
        };
        let Some(pixels) = (w as usize).checked_mul(h as usize) else {
            return Err(format!("皮肤 PNG 尺寸过大或无效（{w}×{h}）"));
        };
        let Some(expected_bytes) = pixels.checked_mul(channels) else {
            return Err(format!("皮肤 PNG 尺寸过大或无效（{w}×{h}）"));
        };
        let Some(rgba_bytes) = pixels.checked_mul(4) else {
            return Err(format!("皮肤 PNG 尺寸过大或无效（{w}×{h}）"));
        };
        if rgba_bytes > MAX_SKIN_DECODE_BYTES {
            return Err(format!("皮肤 PNG 解码内存超限（{w}×{h}）"));
        }
        let data = &buf[..frame.buffer_size()];
        if data.len() < expected_bytes {
            return Err("皮肤 PNG 像素数据不完整".into());
        }
        let mut rgba = Vec::with_capacity(rgba_bytes);
        for i in 0..pixels {
            let o = i * channels;
            let (r, g, b, a) = match channels {
                4 => (data[o], data[o + 1], data[o + 2], data[o + 3]),
                3 => (data[o], data[o + 1], data[o + 2], 255),
                2 => (data[o], data[o], data[o], data[o + 1]),
                _ => (data[o], data[o], data[o], 255),
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
        Ok(Self {
            width: w,
            height: h,
            rgba,
        })
    }

    pub fn is_valid_size(&self) -> bool {
        self.width == 64 && (self.height == 64 || self.height == 32)
    }

    pub fn alpha(&self, x: u32, y: u32) -> u8 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        self.rgba[((y * self.width + x) * 4 + 3) as usize]
    }

    /// "slim" / "classic"。1.8 之前的老皮肤只有 64×32，一律经典模型
    pub fn variant(&self) -> &'static str {
        if self.height == 32 || self.width < 64 || self.height < 64 {
            return "classic";
        }
        let mut empty = 0;
        for y in 20..32 {
            for x in 54..56 {
                if self.alpha(x, y) == 0 {
                    empty += 1;
                }
            }
        }
        // 24 个像素里绝大多数是空的才认 slim，避免描边皮肤被误判
        if empty >= 18 {
            "slim"
        } else {
            "classic"
        }
    }

    /// 手臂宽（皮肤像素）：slim 3，classic 4
    pub fn arm_width(&self) -> f32 {
        if self.variant() == "slim" {
            3.0
        } else {
            4.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_rejects_oversized_dimensions_before_allocation() {
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, MAX_SKIN_DIMENSION + 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer
                .write_image_data(&vec![0u8; (MAX_SKIN_DIMENSION as usize + 1) * 4])
                .unwrap();
        }
        let Err(err) = Skin::decode(&bytes) else {
            panic!("oversized skin should be rejected");
        };
        assert!(err.contains("尺寸"), "{err}");
    }

    #[test]
    fn decode_accepts_standard_skin_dimensions() {
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, 64, 64);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&vec![0u8; 64 * 64 * 4]).unwrap();
        }
        let skin = Skin::decode(&bytes).unwrap();
        assert!(skin.is_valid_size());
    }

    #[test]
    fn decode_converts_16bit_rgba_and_rgb_png_to_rgba8() {
        let mut rgba16 = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut rgba16, 64, 64);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Sixteen);
            let mut writer = enc.write_header().unwrap();
            let mut raw = Vec::with_capacity(64 * 64 * 4 * 2);
            for y in 0..64u32 {
                for x in 0..64u32 {
                    let a: u16 = if (54..56).contains(&x) && (20..32).contains(&y) {
                        0x0000
                    } else {
                        0xFFFF
                    };
                    raw.extend_from_slice(&0x1212u16.to_be_bytes());
                    raw.extend_from_slice(&0x5656u16.to_be_bytes());
                    raw.extend_from_slice(&0x9A9Au16.to_be_bytes());
                    raw.extend_from_slice(&a.to_be_bytes());
                }
            }
            writer.write_image_data(&raw).unwrap();
        }
        let skin = Skin::decode(&rgba16).unwrap();
        assert!(skin.is_valid_size());
        assert_eq!(skin.rgba.len(), 64 * 64 * 4);
        assert_eq!(&skin.rgba[0..4], &[0x12, 0x56, 0x9A, 0xFF]);
        assert_eq!(skin.alpha(54, 20), 0);
        assert_eq!(skin.variant(), "slim");

        let mut rgb16 = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut rgb16, 64, 32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Sixteen);
            let mut writer = enc.write_header().unwrap();
            let mut raw = Vec::with_capacity(64 * 32 * 3 * 2);
            for _ in 0..(64 * 32) {
                raw.extend_from_slice(&0x3434u16.to_be_bytes());
                raw.extend_from_slice(&0x7878u16.to_be_bytes());
                raw.extend_from_slice(&0xBCBCu16.to_be_bytes());
            }
            writer.write_image_data(&raw).unwrap();
        }
        let skin_rgb = Skin::decode(&rgb16).unwrap();
        assert!(skin_rgb.is_valid_size());
        assert_eq!(skin_rgb.rgba.len(), 64 * 32 * 4);
        assert_eq!(&skin_rgb.rgba[0..4], &[0x34, 0x78, 0xBC, 0xFF]);
        assert_eq!(skin_rgb.variant(), "classic");
    }

    fn make_rgba_png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer
                .write_image_data(&vec![128u8; (w as usize) * (h as usize) * 4])
                .unwrap();
        }
        out
    }

    #[test]
    fn decode_rejects_empty_oversized_bytes_and_invalid_png() {
        assert!(Skin::decode(&[]).is_err());
        assert!(Skin::decode(b"not a png").is_err());
        let too_big = vec![0u8; MAX_SKIN_BYTES + 1];
        let err = Skin::decode(&too_big).err().expect("oversized bytes should fail");
        assert!(err.contains("过大"), "{err}");
    }

    #[test]
    fn decode_image_bounded_enforces_bytes_dimensions_and_memory() {
        let small = make_rgba_png(16, 16);
        let decoded = decode_image_bounded(&small, None, 4096, 64, 64 * 1024).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (16, 16));

        // 字节上限边界
        assert!(decode_image_bounded(&small, None, small.len(), 64, 64 * 1024).is_some());
        assert!(decode_image_bounded(&small, None, small.len() - 1, 64, 64 * 1024).is_none());

        // 尺寸上限边界
        let wide = make_rgba_png(65, 16);
        assert!(decode_image_bounded(&wide, Some(image::ImageFormat::Png), 8192, 64, 64 * 1024).is_none());
        assert!(decode_image_bounded(&wide, Some(image::ImageFormat::Png), 8192, 65, 64 * 1024).is_some());

        // 内存上限边界（16*16*4 = 1024）
        assert!(decode_image_bounded(&small, Some(image::ImageFormat::Png), 4096, 64, 1023).is_none());
        assert!(decode_image_bounded(b"invalid", None, 4096, 64, 64 * 1024).is_none());
    }

    #[test]
    fn read_file_bounded_and_decode_file_respect_limits() {
        let dir = crate::util::temp_test_dir("skin-bounded-file");
        let path = dir.join("skin64x32.png");
        let png = make_rgba_png(64, 32);
        std::fs::write(&path, &png).unwrap();

        assert_eq!(read_file_bounded(&path, png.len()).unwrap(), png);
        assert!(read_file_bounded(&path, png.len() - 1).is_err());

        let skin = Skin::decode_file(&path).unwrap();
        assert!(skin.is_valid_size());
        assert_eq!((skin.width, skin.height), (64, 32));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
