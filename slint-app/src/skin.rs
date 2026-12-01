//! 皮肤图处理：解码 PNG → 判定模型（classic / slim）→ 拼正面全身预览
//!
//! 尺寸约定（社区通行）：64×64 与 64×32 两种。model 判定只看右臂背面：
//! 右臂区在 x=40..55，按 4 个面各 4px 排（slim 每面 3px），slim 会留下 x=54/55 两列空白。

use png::Transformations;

pub struct Skin {
    pub width: u32,
    pub height: u32,
    /// RGBA8，行优先
    pub rgba: Vec<u8>,
}

pub struct Preview {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Skin {
    /// 解码任意 PNG 皮肤：调色板、灰度、16 位都会先展开成 8 位 RGBA
    pub fn decode(png: &[u8]) -> Result<Self, String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
        decoder.set_transformations(Transformations::EXPAND | Transformations::ALPHA);
        let mut reader = decoder
            .read_info()
            .map_err(|_| "这个文件不是有效的 PNG".to_string())?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let frame = reader
            .next_frame(&mut buf)
            .map_err(|e| format!("读取皮肤像素失败：{e}"))?;
        let (w, h) = (frame.width, frame.height);
        let channels = match frame.color_type {
            png::ColorType::Rgba => 4,
            png::ColorType::Rgb => 3,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Grayscale => 1,
            // EXPAND 后理论上不会再出现 Indexed
            png::ColorType::Indexed => return Err("皮肤 PNG 的调色板解不开，换一张试试".into()),
        };
        let data = &buf[..frame.buffer_size()];
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) as usize {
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

    fn alpha(&self, x: u32, y: u32) -> u8 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        self.rgba[((y * self.width + x) * 4 + 3) as usize]
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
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

    /// 手臂正面宽度（皮肤像素）：slim 3，classic 4
    pub fn arm_width(&self) -> u32 {
        if self.variant() == "slim" {
            3
        } else {
            4
        }
    }

    fn blit(&self, canvas: &mut [u8], cw: u32, sx: u32, sy: u32, sw: u32, sh: u32, dx: u32, dy: u32) {
        for yy in 0..sh {
            for xx in 0..sw {
                let (px, py) = (sx + xx, sy + yy);
                if px >= self.width || py >= self.height {
                    continue;
                }
                let p = self.pixel(px, py);
                if p[3] == 0 {
                    continue;
                }
                let di = (((dy + yy) * cw + (dx + xx)) * 4) as usize;
                if di + 4 > canvas.len() {
                    continue;
                }
                if p[3] == 255 {
                    canvas[di..di + 4].copy_from_slice(&p);
                } else {
                    // 外层半透明像素按 alpha 混合到底层
                    let a = p[3] as f32 / 255.0;
                    for k in 0..3 {
                        let dst = canvas[di + k] as f32;
                        canvas[di + k] = (p[k] as f32 * a + dst * (1.0 - a)).round() as u8;
                    }
                    canvas[di + 3] = canvas[di + 3].max(p[3]);
                }
            }
        }
    }

    /// 正面全身图：头 8 + 身体 12 + 腿 12 = 32 高，宽 8 + 手臂×2
    /// 先画底层再叠外层（帽子 / 外套 / 袖子 / 裤腿）
    pub fn front_preview(&self, scale: u32) -> Option<Preview> {
        if self.width < 64 || self.height < 64 {
            return None;
        }
        let scale = scale.max(1);
        let arm = self.arm_width();
        let w = 8 + arm * 2;
        let h = 32u32;
        let mut canvas = vec![0u8; (w * h * 4) as usize];

        // 腿：右腿在画面左侧、左腿在右侧
        self.blit(&mut canvas, w, 4, 20, 4, 12, arm, 20);
        self.blit(&mut canvas, w, 20, 52, 4, 12, arm + 4, 20);
        self.blit(&mut canvas, w, 4, 36, 4, 12, arm, 20);
        self.blit(&mut canvas, w, 4, 52, 4, 12, arm + 4, 20);

        // 身体
        self.blit(&mut canvas, w, 20, 20, 8, 12, arm, 8);
        self.blit(&mut canvas, w, 20, 36, 8, 12, arm, 8);

        // 手臂：右臂 front 从 (44,20)，左臂 front 从 (36,52)，袖子层同理
        self.blit(&mut canvas, w, 44, 20, arm, 12, 0, 8);
        self.blit(&mut canvas, w, 36, 52, arm, 12, arm + 8, 8);
        self.blit(&mut canvas, w, 44, 36, arm, 12, 0, 8);
        self.blit(&mut canvas, w, 52, 52, arm, 12, arm + 8, 8);

        // 头
        self.blit(&mut canvas, w, 8, 8, 8, 8, arm, 0);
        self.blit(&mut canvas, w, 40, 8, 8, 8, arm, 0);

        // 最近邻放大
        let (ow, oh) = (w * scale, h * scale);
        let mut out = vec![0u8; (ow * oh * 4) as usize];
        for y in 0..oh {
            for x in 0..ow {
                let si = (((y / scale) * w + (x / scale)) * 4) as usize;
                let di = ((y * ow + x) * 4) as usize;
                out[di..di + 4].copy_from_slice(&canvas[si..si + 4]);
            }
        }
        Some(Preview {
            width: ow,
            height: oh,
            rgba: out,
        })
    }
}
