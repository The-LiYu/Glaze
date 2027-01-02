//! 皮肤图处理：解码 PNG、判定模型（classic / slim）。
//!
//! 尺寸约定（社区通行）：64×64 与 64×32 两种。模型判定只看右臂背面：
//! 右臂区在 x=40..55，classic 每面 4px 排满；slim 每面只画 3px，右臂最右两列
//! （x=54/55）会空出来，所以那两列是否透明就是最可靠的判据。

use png::Transformations;

/// 皮肤尺寸上限：只接受远大于标准皮肤的小图，拒绝解压炸弹式超大尺寸。
const MAX_SKIN_DIMENSION: u32 = 1024;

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
    /// 解码任意 PNG 皮肤：调色板、灰度、16 位都会先展开成 8 位 RGBA
    pub fn decode(png: &[u8]) -> Result<Self, String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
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
        let mut buf = vec![0u8; reader.output_buffer_size()];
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
        let data = &buf[..frame.buffer_size()];
        if data.len() < expected_bytes {
            return Err("皮肤 PNG 像素数据不完整".into());
        }
        let mut rgba = Vec::with_capacity(pixels * 4);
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
}
