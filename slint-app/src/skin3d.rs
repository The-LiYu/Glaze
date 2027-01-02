//! 皮肤 3D 预览：不依赖 GPU，纯 CPU 正交投影 + z-buffer 光栅化。
//!
//! 模型按 Minecraft 玩家模型搭：头 8×8×8、身体 8×12×4、手臂 (4|3)×12×4、腿 4×12×4，
//! 第二层（帽子/外套/袖子/裤腿）是同样的盒子每边放大 0.5 像素，所以帽檐、袖口会自然凸出。
//! 只渲染一次静态图，换皮肤时重算，开销在几十毫秒量级。

use crate::skin::{Preview, Skin};

/// 相机：绕 Y 转一点露出侧面，再略微俯视，最像 3D 皮肤预览
const YAW: f32 = 0.42; // ≈ 24°
const PITCH: f32 = 0.20; // ≈ 11°

/// 一层盒子：几何尺寸 + 它在贴图上的展开原点
struct Part {
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    z0: f32,
    z1: f32,
    /// 贴图展开原点（左上角）
    bx: i32,
    by: i32,
    /// 盒子宽 / 高 / 厚（贴图像素）
    w: i32,
    h: i32,
    depth: i32,
    /// 第二层每边放大多少像素（内层 0）
    grow: f32,
}

#[derive(Clone, Copy)]
enum Face {
    Top,
    Bottom,
    Right,
    Front,
    Left,
    Back,
}

impl Part {
    /// `bounds` 依次是 x / y / z 三段区间，打包传避免参数过长
    fn new(bounds: [(f32, f32); 3], bx: i32, by: i32, w: i32, h: i32, depth: i32) -> Self {
        let [(x0, x1), (y0, y1), (z0, z1)] = bounds;
        Self {
            x0,
            x1,
            y0,
            y1,
            z0,
            z1,
            bx,
            by,
            w,
            h,
            depth,
            grow: 0.0,
        }
    }

    fn outer(mut self, bx: i32, by: i32) -> Self {
        self.bx = bx;
        self.by = by;
        self.grow = 0.5;
        self
    }

    fn bounds(&self) -> (f32, f32, f32, f32, f32, f32) {
        let g = self.grow;
        (
            self.x0 - g,
            self.x1 + g,
            self.y0 - g,
            self.y1 + g,
            self.z0 - g,
            self.z1 + g,
        )
    }

    /// 某个面在贴图上的矩形 (x, y, w, h)
    fn face_uv(&self, face: Face) -> (i32, i32, i32, i32) {
        let (bx, by, w, h, d) = (self.bx, self.by, self.w, self.h, self.depth);
        match face {
            Face::Top => (bx + d, by, w, d),
            Face::Bottom => (bx + d + w, by, w, d),
            Face::Right => (bx, by + d, d, h),
            Face::Front => (bx + d, by + d, w, h),
            Face::Left => (bx + d + w, by + d, d, h),
            Face::Back => (bx + d + w + d, by + d, w, h),
        }
    }

    /// 面的四个角：贴图左上、右上、右下、左下（世界坐标，y 向上）
    fn face_corners(&self, face: Face) -> [(f32, f32, f32); 4] {
        let g = self.grow;
        let (x0, x1) = (self.x0 - g, self.x1 + g);
        let (y0, y1) = (self.y0 - g, self.y1 + g);
        let (z0, z1) = (self.z0 - g, self.z1 + g);
        match face {
            // 正面：观察者左 = -x，贴图上 = +y
            Face::Front => [
                (x0, y1, z1),
                (x1, y1, z1),
                (x1, y0, z1),
                (x0, y0, z1),
            ],
            // 背面：从 -z 看，观察者左 = +x
            Face::Back => [
                (x1, y1, z0),
                (x0, y1, z0),
                (x0, y0, z0),
                (x1, y0, z0),
            ],
            // 玩家左侧 (+x)：观察者左 = -z
            Face::Left => [
                (x1, y1, z0),
                (x1, y1, z1),
                (x1, y0, z1),
                (x1, y0, z0),
            ],
            // 玩家右侧 (-x)：观察者左 = +z
            Face::Right => [
                (x0, y1, z1),
                (x0, y1, z0),
                (x0, y0, z0),
                (x0, y0, z1),
            ],
            // 顶面：贴图上 = -z（后脑勺）
            Face::Top => [
                (x0, y1, z0),
                (x1, y1, z0),
                (x1, y1, z1),
                (x0, y1, z1),
            ],
            // 底面：贴图上 = +z
            Face::Bottom => [
                (x0, y0, z1),
                (x1, y0, z1),
                (x1, y0, z0),
                (x0, y0, z0),
            ],
        }
    }

    fn shade(&self, face: Face) -> f32 {
        match face {
            Face::Top => 1.0,
            Face::Front => 0.93,
            Face::Left | Face::Right => 0.84,
            Face::Back => 0.74,
            Face::Bottom => 0.62,
        }
    }
}

struct Camera {
    sin_yaw: f32,
    cos_yaw: f32,
    sin_pitch: f32,
    cos_pitch: f32,
    /// 旋转中心（模型腰部）
    pivot_y: f32,
}

impl Camera {
    fn new() -> Self {
        Self {
            sin_yaw: YAW.sin(),
            cos_yaw: YAW.cos(),
            sin_pitch: PITCH.sin(),
            cos_pitch: PITCH.cos(),
            pivot_y: 16.0,
        }
    }

    /// 世界坐标 → (屏幕 x, 屏幕 y（向下）, 深度（越小越近）)
    ///
    /// 相机站在 +z 一侧朝 -z 看，所以 +z（正面）的点深度更小。
    fn project(&self, p: (f32, f32, f32)) -> (f32, f32, f32) {
        let (x, y, z) = (p.0, p.1 - self.pivot_y, p.2);
        let x1 = x * self.cos_yaw + z * self.sin_yaw;
        let z1 = -x * self.sin_yaw + z * self.cos_yaw;
        let y2 = y * self.cos_pitch - z1 * self.sin_pitch;
        let z2 = y * self.sin_pitch + z1 * self.cos_pitch;
        (x1, -y2, -z2)
    }
}

/// 渲染正面略偏的立体视图。`px` 是每个皮肤像素占多少屏幕像素，模型按贴图像素自动判定
pub fn render(skin: &Skin, px: f32) -> Option<Preview> {
    render_with_variant(skin, px, skin.variant() == "slim")
}

/// 渲染正面略偏的立体视图，按指定模型宽度（slim 3px / classic 4px）构建手臂
pub fn render_with_variant(skin: &Skin, px: f32, slim: bool) -> Option<Preview> {
    if skin.width < 64 || skin.height < 64 {
        return None;
    }
    let aw = if slim { 3.0 } else { 4.0 };

    // 内层 + 第二层，几何一致、只是第二层每边大 0.5 像素
    let parts: Vec<Part> = vec![
        // 头
        Part::new([(-4.0, 4.0), (24.0, 32.0), (-4.0, 4.0)], 0, 0, 8, 8, 8),
        Part::new([(-4.0, 4.0), (24.0, 32.0), (-4.0, 4.0)], 32, 0, 8, 8, 8).outer(32, 0),
        // 身体
        Part::new([(-4.0, 4.0), (12.0, 24.0), (-2.0, 2.0)], 16, 16, 8, 12, 4),
        Part::new([(-4.0, 4.0), (12.0, 24.0), (-2.0, 2.0)], 16, 16, 8, 12, 4).outer(16, 32),
        // 右臂（玩家右 = 画面左）
        Part::new([(-4.0 - aw, -4.0), (12.0, 24.0), (-2.0, 2.0)], 40, 16, aw as i32, 12, 4),
        Part::new([(-4.0 - aw, -4.0), (12.0, 24.0), (-2.0, 2.0)], 40, 16, aw as i32, 12, 4).outer(40, 32),
        // 左臂
        Part::new([(4.0, 4.0 + aw), (12.0, 24.0), (-2.0, 2.0)], 32, 48, aw as i32, 12, 4),
        Part::new([(4.0, 4.0 + aw), (12.0, 24.0), (-2.0, 2.0)], 32, 48, aw as i32, 12, 4).outer(48, 48),
        // 右腿
        Part::new([(-4.0, 0.0), (0.0, 12.0), (-2.0, 2.0)], 0, 16, 4, 12, 4),
        Part::new([(-4.0, 0.0), (0.0, 12.0), (-2.0, 2.0)], 0, 16, 4, 12, 4).outer(0, 32),
        // 左腿
        Part::new([(0.0, 4.0), (0.0, 12.0), (-2.0, 2.0)], 16, 48, 4, 12, 4),
        Part::new([(0.0, 4.0), (0.0, 12.0), (-2.0, 2.0)], 16, 48, 4, 12, 4).outer(0, 48),
    ];

    let cam = Camera::new();

    // 先量出投影后的包围盒
    let mut minx = f32::MAX;
    let mut maxx = f32::MIN;
    let mut miny = f32::MAX;
    let mut maxy = f32::MIN;
    for part in &parts {
        let (x0, x1, y0, y1, z0, z1) = part.bounds();
        for corner in [
            (x0, y0, z0),
            (x0, y0, z1),
            (x0, y1, z0),
            (x0, y1, z1),
            (x1, y0, z0),
            (x1, y0, z1),
            (x1, y1, z0),
            (x1, y1, z1),
        ] {
            let (sx, sy, _) = cam.project(corner);
            minx = minx.min(sx);
            maxx = maxx.max(sx);
            miny = miny.min(sy);
            maxy = maxy.max(sy);
        }
    }

    // 四周留一圈透明边，贴到界面上不至于顶到框
    let pad = 1.2;
    minx -= pad;
    maxx += pad;
    miny -= pad;
    maxy += pad;

    // 2 倍超采样，边缘不至于锯齿拉满
    const SS: u32 = 2;
    let w = ((maxx - minx) * px).ceil().max(1.0) as u32;
    let h = ((maxy - miny) * px).ceil().max(1.0) as u32;
    let (iw, ih) = (w * SS, h * SS);
    let step = px * SS as f32;

    // 累积缓冲：颜色 + 覆盖率（超采样下采样用）
    let mut color = vec![0f32; (iw * ih * 4) as usize];
    let mut depth = vec![f32::MAX; (iw * ih) as usize];

    for part in &parts {
        for face in [
            Face::Front,
            Face::Back,
            Face::Left,
            Face::Right,
            Face::Top,
            Face::Bottom,
        ] {
            let (ux, uy, uw, uh) = part.face_uv(face);
            if uw <= 0 || uh <= 0 {
                continue;
            }
            let corners = part.face_corners(face);
            // 屏幕坐标 + 纹理坐标（左上、右上、右下、左下）
            let mut pts = [(0f32, 0f32, 0f32, 0f32, 0f32); 4];
            let uv = [
                (ux as f32, uy as f32),
                ((ux + uw) as f32, uy as f32),
                ((ux + uw) as f32, (uy + uh) as f32),
                (ux as f32, (uy + uh) as f32),
            ];
            for i in 0..4 {
                let (sx, sy, d) = cam.project(corners[i]);
                pts[i] = (
                    (sx - minx) * step,
                    (sy - miny) * step,
                    d,
                    uv[i].0,
                    uv[i].1,
                );
            }
            let shade = part.shade(face);
            for tri in [[0usize, 1, 2], [0, 2, 3]] {
                rasterize(
                    skin,
                    &pts,
                    tri,
                    shade,
                    (iw, ih),
                    &mut color,
                    &mut depth,
                );
            }
        }
    }

    // 下采样成 RGBA8
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0f32; 4];
            let mut n = 0f32;
            for dy in 0..SS {
                for dx in 0..SS {
                    let ix = x * SS + dx;
                    let iy = y * SS + dy;
                    let i = ((iy * iw + ix) * 4) as usize;
                    if color[i + 3] > 0.0 {
                        acc[0] += color[i];
                        acc[1] += color[i + 1];
                        acc[2] += color[i + 2];
                        acc[3] += color[i + 3];
                    }
                    n += 1.0;
                }
            }
            let o = ((y * w + x) * 4) as usize;
            if acc[3] <= 0.0 {
                continue;
            }
            let a = acc[3] / n;
            let alpha = a.clamp(0.0, 1.0);
            // 颜色按已覆盖样本归一，避免边缘发暗
            let covered = (acc[3] / 1.0).max(1.0);
            out[o] = ((acc[0] / covered) * 255.0).clamp(0.0, 255.0) as u8;
            out[o + 1] = ((acc[1] / covered) * 255.0).clamp(0.0, 255.0) as u8;
            out[o + 2] = ((acc[2] / covered) * 255.0).clamp(0.0, 255.0) as u8;
            out[o + 3] = (alpha * 255.0).round() as u8;
        }
    }

    Some(Preview {
        width: w,
        height: h,
        rgba: out,
    })
}

/// 光栅化一个三角形：重心坐标插值纹理坐标和深度，写 z-buffer
fn rasterize(
    skin: &Skin,
    pts: &[(f32, f32, f32, f32, f32); 4],
    tri: [usize; 3],
    shade: f32,
    (bw, bh): (u32, u32),
    color: &mut [f32],
    depth: &mut [f32],
) {
    let (x0, y0) = (pts[tri[0]].0, pts[tri[0]].1);
    let (x1, y1) = (pts[tri[1]].0, pts[tri[1]].1);
    let (x2, y2) = (pts[tri[2]].0, pts[tri[2]].1);
    let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
    if area.abs() < 1e-6 {
        return;
    }
    let minx = x0.min(x1).min(x2).floor().max(0.0) as i32;
    let maxx = x0.max(x1).max(x2).ceil().min(bw as f32 - 1.0) as i32;
    let miny = y0.min(y1).min(y2).floor().max(0.0) as i32;
    let maxy = y0.max(y1).max(y2).ceil().min(bh as f32 - 1.0) as i32;
    if minx > maxx || miny > maxy {
        return;
    }
    for py in miny..=maxy {
        for pxx in minx..=maxx {
            let px = pxx as f32 + 0.5;
            let pyf = py as f32 + 0.5;
            let w0 = ((x1 - px) * (y2 - pyf) - (x2 - px) * (y1 - pyf)) / area;
            let w1 = ((x2 - px) * (y0 - pyf) - (x0 - px) * (y2 - pyf)) / area;
            let w2 = 1.0 - w0 - w1;
            if w0 < -0.0001 || w1 < -0.0001 || w2 < -0.0001 {
                continue;
            }
            // 深度（正交投影下线性可插）
            let d = w0 * pts[tri[0]].2 + w1 * pts[tri[1]].2 + w2 * pts[tri[2]].2;
            let i = (py * bw as i32 + pxx) as usize;
            if d >= depth[i] {
                continue;
            }
            // 纹理坐标
            let u = w0 * pts[tri[0]].3 + w1 * pts[tri[1]].3 + w2 * pts[tri[2]].3;
            let v = w0 * pts[tri[0]].4 + w1 * pts[tri[1]].4 + w2 * pts[tri[2]].4;
            let tx = u.floor().clamp(0.0, skin.width as f32 - 1.0) as u32;
            let ty = v.floor().clamp(0.0, skin.height as f32 - 1.0) as u32;
            let si = ((ty * skin.width + tx) * 4) as usize;
            let a = skin.rgba[si + 3] as f32 / 255.0;
            if a <= 0.0 {
                continue;
            }
            depth[i] = d;
            let ci = i * 4;
            color[ci] = skin.rgba[si] as f32 / 255.0 * shade;
            color[ci + 1] = skin.rgba[si + 1] as f32 / 255.0 * shade;
            color[ci + 2] = skin.rgba[si + 2] as f32 / 255.0 * shade;
            color[ci + 3] = a;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_with_variant_changes_arm_geometry_for_same_skin() {
        let mut rgba = vec![0u8; 64 * 64 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[120, 180, 220, 255]);
        }
        let skin = Skin {
            width: 64,
            height: 64,
            rgba,
        };
        assert_eq!(skin.variant(), "classic");
        let classic = render_with_variant(&skin, 4.0, false).expect("classic render");
        let slim = render_with_variant(&skin, 4.0, true).expect("slim render");
        assert!(
            classic.width != slim.width || classic.rgba != slim.rgba,
            "slim and classic renders should differ"
        );
    }
}
