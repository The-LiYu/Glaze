//! 皮肤 3D 预览：不依赖 GPU，纯 CPU 正交投影 + z-buffer 光栅化。
//!
//! 模型按 Minecraft 玩家模型搭：头 8×8×8、身体 8×12×4、手臂 (4|3)×12×4、腿 4×12×4，
//! 第二层按 Minecraft 原版外扩：帽子 0.5 像素，外套/袖子/裤腿 0.25 像素。
//! 兼容 64×64 与旧版 64×32（镜像复用右臂/右腿）。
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
    /// 是否为第二层（帽子/外套/袖子/裤腿）
    is_outer: bool,
    /// 是否水平镜像 UV（用于 64×32 旧皮肤左臂/左腿）
    mirror_u: bool,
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
            is_outer: false,
            mirror_u: false,
        }
    }

    fn outer(mut self, bx: i32, by: i32, grow: f32) -> Self {
        self.bx = bx;
        self.by = by;
        self.grow = grow;
        self.is_outer = true;
        self
    }

    fn mirrored(mut self) -> Self {
        self.mirror_u = true;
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
        let face = if self.mirror_u {
            match face {
                Face::Left => Face::Right,
                Face::Right => Face::Left,
                other => other,
            }
        } else {
            face
        };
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
            // 玩家左侧 (+x)：贴图左缘接正面 (+z)，右缘接背面 (-z)
            Face::Left => [
                (x1, y1, z1),
                (x1, y1, z0),
                (x1, y0, z0),
                (x1, y0, z1),
            ],
            // 玩家右侧 (-x)：贴图右缘接正面 (+z)，左缘接背面 (-z)
            Face::Right => [
                (x0, y1, z0),
                (x0, y1, z1),
                (x0, y0, z1),
                (x0, y0, z0),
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

const ALL_FACES: [Face; 6] = [
    Face::Front,
    Face::Back,
    Face::Left,
    Face::Right,
    Face::Top,
    Face::Bottom,
];

fn build_parts(is_legacy: bool, aw: f32) -> Vec<Part> {
    let mut parts = vec![
        // 头（第二层外扩 0.5）
        Part::new([(-4.0, 4.0), (24.0, 32.0), (-4.0, 4.0)], 0, 0, 8, 8, 8),
        Part::new([(-4.0, 4.0), (24.0, 32.0), (-4.0, 4.0)], 32, 0, 8, 8, 8).outer(32, 0, 0.5),
        // 身体
        Part::new([(-4.0, 4.0), (12.0, 24.0), (-2.0, 2.0)], 16, 16, 8, 12, 4),
    ];
    if !is_legacy {
        parts.push(
            Part::new([(-4.0, 4.0), (12.0, 24.0), (-2.0, 2.0)], 16, 16, 8, 12, 4)
                .outer(16, 32, 0.25),
        );
    }
    // 右臂（玩家右 = 画面左）
    parts.push(Part::new(
        [(-4.0 - aw, -4.0), (12.0, 24.0), (-2.0, 2.0)],
        40,
        16,
        aw as i32,
        12,
        4,
    ));
    if !is_legacy {
        parts.push(
            Part::new(
                [(-4.0 - aw, -4.0), (12.0, 24.0), (-2.0, 2.0)],
                40,
                16,
                aw as i32,
                12,
                4,
            )
            .outer(40, 32, 0.25),
        );
    }
    // 左臂
    if is_legacy {
        parts.push(
            Part::new([(4.0, 4.0 + aw), (12.0, 24.0), (-2.0, 2.0)], 40, 16, 4, 12, 4).mirrored(),
        );
    } else {
        parts.push(Part::new(
            [(4.0, 4.0 + aw), (12.0, 24.0), (-2.0, 2.0)],
            32,
            48,
            aw as i32,
            12,
            4,
        ));
        parts.push(
            Part::new(
                [(4.0, 4.0 + aw), (12.0, 24.0), (-2.0, 2.0)],
                32,
                48,
                aw as i32,
                12,
                4,
            )
            .outer(48, 48, 0.25),
        );
    }
    // 右腿
    parts.push(Part::new([(-4.0, 0.0), (0.0, 12.0), (-2.0, 2.0)], 0, 16, 4, 12, 4));
    if !is_legacy {
        parts.push(
            Part::new([(-4.0, 0.0), (0.0, 12.0), (-2.0, 2.0)], 0, 16, 4, 12, 4)
                .outer(0, 32, 0.25),
        );
    }
    // 左腿
    if is_legacy {
        parts.push(Part::new([(0.0, 4.0), (0.0, 12.0), (-2.0, 2.0)], 0, 16, 4, 12, 4).mirrored());
    } else {
        parts.push(Part::new([(0.0, 4.0), (0.0, 12.0), (-2.0, 2.0)], 16, 48, 4, 12, 4));
        parts.push(
            Part::new([(0.0, 4.0), (0.0, 12.0), (-2.0, 2.0)], 16, 48, 4, 12, 4)
                .outer(0, 48, 0.25),
        );
    }
    parts
}

fn rect_has_translucent(skin: &Skin, (ux, uy, uw, uh): (i32, i32, i32, i32)) -> bool {
    let x0 = ux.max(0) as u32;
    let y0 = uy.max(0) as u32;
    let x1 = (ux + uw).min(skin.width as i32).max(0) as u32;
    let y1 = (uy + uh).min(skin.height as i32).max(0) as u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let a = skin.rgba[((y * skin.width + x) * 4 + 3) as usize];
            if a > 0 && a < 255 {
                return true;
            }
        }
    }
    false
}

/// 渲染正面略偏的立体视图。`px` 是每个皮肤像素占多少屏幕像素，模型按贴图像素自动判定
pub fn render(skin: &Skin, px: f32) -> Option<Preview> {
    render_with_variant(skin, px, skin.variant() == "slim")
}

/// 渲染正面略偏的立体视图，按指定模型宽度（slim 3px / classic 4px）构建手臂
pub fn render_with_variant(skin: &Skin, px: f32, slim: bool) -> Option<Preview> {
    if skin.width < 64 || skin.height < 32 {
        return None;
    }
    let is_legacy = skin.height < 64;
    let aw = if is_legacy {
        4.0
    } else if slim {
        3.0
    } else {
        4.0
    };

    let parts = build_parts(is_legacy, aw);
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

    // 累积缓冲：预乘 RGBA（超采样下采样用）
    let mut color = vec![0f32; (iw * ih * 4) as usize];
    let mut depth = vec![f32::MAX; (iw * ih) as usize];
    type TranslucentFace = (f32, [(f32, f32, f32, f32, f32); 4], (i32, i32, i32, i32), f32);
    let mut translucent_faces: Vec<TranslucentFace> = Vec::new();

    // Pass 1：先画不透明像素（内层剔除背面，外层双面只写 alpha == 255）
    for part in &parts {
        for face in ALL_FACES {
            let uv_rect @ (ux, uy, uw, uh) = part.face_uv(face);
            if uw <= 0 || uh <= 0 {
                continue;
            }
            let corners = part.face_corners(face);
            // 屏幕坐标 + 纹理坐标（左上、右上、右下、左下）
            let mut pts = [(0f32, 0f32, 0f32, 0f32, 0f32); 4];
            let uv = if part.mirror_u {
                [
                    ((ux + uw) as f32, uy as f32),
                    (ux as f32, uy as f32),
                    (ux as f32, (uy + uh) as f32),
                    ((ux + uw) as f32, (uy + uh) as f32),
                ]
            } else {
                [
                    (ux as f32, uy as f32),
                    ((ux + uw) as f32, uy as f32),
                    ((ux + uw) as f32, (uy + uh) as f32),
                    (ux as f32, (uy + uh) as f32),
                ]
            };
            let mut center_depth = 0.0;
            for i in 0..4 {
                let (sx, sy, d) = cam.project(corners[i]);
                center_depth += d;
                pts[i] = (
                    (sx - minx) * step,
                    (sy - miny) * step,
                    d,
                    uv[i].0,
                    uv[i].1,
                );
            }
            center_depth *= 0.25;
            let shade = part.shade(face);
            let mode = if part.is_outer {
                PassMode::OuterOpaque
            } else {
                PassMode::InnerOpaque
            };
            for tri in [[0usize, 1, 2], [0, 2, 3]] {
                rasterize(
                    skin,
                    &pts,
                    tri,
                    uv_rect,
                    shade,
                    mode,
                    (iw, ih),
                    &mut color,
                    &mut depth,
                );
            }
            if part.is_outer && rect_has_translucent(skin, uv_rect) {
                translucent_faces.push((center_depth, pts, uv_rect, shade));
            }
        }
    }

    // Pass 2：半透明外层像素按面中心深度由远到近混合（不改写 z-buffer）
    translucent_faces.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, pts, uv_rect, shade) in translucent_faces {
        for tri in [[0usize, 1, 2], [0, 2, 3]] {
            rasterize(
                skin,
                &pts,
                tri,
                uv_rect,
                shade,
                PassMode::OuterTranslucent,
                (iw, ih),
                &mut color,
                &mut depth,
            );
        }
    }

    // 下采样成 RGBA8（预乘平均）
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
                    acc[0] += color[i];
                    acc[1] += color[i + 1];
                    acc[2] += color[i + 2];
                    acc[3] += color[i + 3];
                    n += 1.0;
                }
            }
            let o = ((y * w + x) * 4) as usize;
            if acc[3] <= 0.0 {
                continue;
            }
            let alpha = (acc[3] / n).clamp(0.0, 1.0);
            out[o] = ((acc[0] / acc[3]) * 255.0).clamp(0.0, 255.0).round() as u8;
            out[o + 1] = ((acc[1] / acc[3]) * 255.0).clamp(0.0, 255.0).round() as u8;
            out[o + 2] = ((acc[2] / acc[3]) * 255.0).clamp(0.0, 255.0).round() as u8;
            out[o + 3] = (alpha * 255.0).clamp(0.0, 255.0).round() as u8;
        }
    }

    Some(Preview {
        width: w,
        height: h,
        rgba: out,
    })
}

#[derive(Clone, Copy)]
enum PassMode {
    InnerOpaque,
    OuterOpaque,
    OuterTranslucent,
}

/// 光栅化一个三角形：重心坐标插值纹理坐标和深度，写 z-buffer 或做预乘混合
#[allow(clippy::too_many_arguments)]
fn rasterize(
    skin: &Skin,
    pts: &[(f32, f32, f32, f32, f32); 4],
    tri: [usize; 3],
    (ux, uy, uw, uh): (i32, i32, i32, i32),
    shade: f32,
    mode: PassMode,
    (bw, bh): (u32, u32),
    color: &mut [f32],
    depth: &mut [f32],
) {
    let (x0, y0) = (pts[tri[0]].0, pts[tri[0]].1);
    let (x1, y1) = (pts[tri[1]].0, pts[tri[1]].1);
    let (x2, y2) = (pts[tri[2]].0, pts[tri[2]].1);
    let area = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
    match mode {
        PassMode::InnerOpaque => {
            if area <= 1e-6 {
                return;
            }
        }
        PassMode::OuterOpaque | PassMode::OuterTranslucent => {
            if area.abs() < 1e-6 {
                return;
            }
        }
    }
    let minx = x0.min(x1).min(x2).floor().max(0.0) as i32;
    let maxx = x0.max(x1).max(x2).ceil().min(bw as f32 - 1.0) as i32;
    let miny = y0.min(y1).min(y2).floor().max(0.0) as i32;
    let maxy = y0.max(y1).max(y2).ceil().min(bh as f32 - 1.0) as i32;
    if minx > maxx || miny > maxy {
        return;
    }
    let u_min = ux.max(0) as f32;
    let u_max = (ux + uw - 1).min(skin.width as i32 - 1).max(ux.max(0)) as f32;
    let v_min = uy.max(0) as f32;
    let v_max = (uy + uh - 1).min(skin.height as i32 - 1).max(uy.max(0)) as f32;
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
            // 纹理坐标：钳制到当前面 UV 矩形内，防止边界像素串采邻面
            let u = w0 * pts[tri[0]].3 + w1 * pts[tri[1]].3 + w2 * pts[tri[2]].3;
            let v = w0 * pts[tri[0]].4 + w1 * pts[tri[1]].4 + w2 * pts[tri[2]].4;
            let tx = u.floor().clamp(u_min, u_max) as u32;
            let ty = v.floor().clamp(v_min, v_max) as u32;
            let si = ((ty * skin.width + tx) * 4) as usize;
            let a_u8 = skin.rgba[si + 3];
            let ci = i * 4;
            match mode {
                PassMode::InnerOpaque => {
                    if a_u8 == 0 {
                        continue;
                    }
                    depth[i] = d;
                    color[ci] = skin.rgba[si] as f32 / 255.0 * shade;
                    color[ci + 1] = skin.rgba[si + 1] as f32 / 255.0 * shade;
                    color[ci + 2] = skin.rgba[si + 2] as f32 / 255.0 * shade;
                    color[ci + 3] = 1.0;
                }
                PassMode::OuterOpaque => {
                    if a_u8 != 255 {
                        continue;
                    }
                    depth[i] = d;
                    color[ci] = skin.rgba[si] as f32 / 255.0 * shade;
                    color[ci + 1] = skin.rgba[si + 1] as f32 / 255.0 * shade;
                    color[ci + 2] = skin.rgba[si + 2] as f32 / 255.0 * shade;
                    color[ci + 3] = 1.0;
                }
                PassMode::OuterTranslucent => {
                    if a_u8 == 0 || a_u8 == 255 {
                        continue;
                    }
                    let a = a_u8 as f32 / 255.0;
                    let sr = skin.rgba[si] as f32 / 255.0 * shade * a;
                    let sg = skin.rgba[si + 1] as f32 / 255.0 * shade * a;
                    let sb = skin.rgba[si + 2] as f32 / 255.0 * shade * a;
                    let inv = 1.0 - a;
                    color[ci] = sr + color[ci] * inv;
                    color[ci + 1] = sg + color[ci + 1] * inv;
                    color[ci + 2] = sb + color[ci + 2] * inv;
                    color[ci + 3] = a + color[ci + 3] * inv;
                }
            }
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

    fn fill_rect(skin: &mut Skin, x0: u32, y0: u32, w: u32, h: u32, rgba: [u8; 4]) {
        for y in y0..(y0 + h) {
            for x in x0..(x0 + w) {
                let i = ((y * skin.width + x) * 4) as usize;
                skin.rgba[i..i + 4].copy_from_slice(&rgba);
            }
        }
    }

    fn face_signed_area(cam: &Camera, part: &Part, face: Face) -> f32 {
        let c = part.face_corners(face);
        let p0 = cam.project(c[0]);
        let p1 = cam.project(c[1]);
        let p2 = cam.project(c[2]);
        (p1.0 - p0.0) * (p2.1 - p0.1) - (p2.0 - p0.0) * (p1.1 - p0.1)
    }

    #[test]
    fn side_faces_match_front_edge_and_outward_winding() {
        let cam = Camera::new();
        let head = Part::new([(-4.0, 4.0), (24.0, 32.0), (-4.0, 4.0)], 0, 0, 8, 8, 8);
        assert!(face_signed_area(&cam, &head, Face::Front) > 0.0);
        assert!(face_signed_area(&cam, &head, Face::Top) > 0.0);
        assert!(face_signed_area(&cam, &head, Face::Right) > 0.0);
        assert!(face_signed_area(&cam, &head, Face::Back) < 0.0);
        assert!(face_signed_area(&cam, &head, Face::Left) < 0.0);
        assert!(face_signed_area(&cam, &head, Face::Bottom) < 0.0);

        let mut skin = Skin {
            width: 64,
            height: 64,
            rgba: vec![0u8; 64 * 64 * 4],
        };
        // 头 Right 面 (0..8, 8..16)：x=7 紧邻正面涂红，x=0 靠背面涂蓝
        fill_rect(&mut skin, 0, 8, 8, 8, [128, 128, 128, 255]);
        fill_rect(&mut skin, 7, 8, 1, 8, [255, 0, 0, 255]);
        fill_rect(&mut skin, 0, 8, 1, 8, [0, 0, 255, 255]);
        // 头 Front 面 (8..16, 8..16) 涂绿
        fill_rect(&mut skin, 8, 8, 8, 8, [0, 255, 0, 255]);

        let p = render(&skin, 6.0).expect("render");
        let mut seam_rows = Vec::new();
        for y in 0..p.height {
            let mut max_blue_x = None;
            let mut min_red_x = None;
            let mut max_red_x = None;
            let mut min_green_x = None;
            for x in 0..p.width {
                let i = ((y * p.width + x) * 4) as usize;
                let (r, g, b, a) = (p.rgba[i], p.rgba[i + 1], p.rgba[i + 2], p.rgba[i + 3]);
                if a < 200 {
                    continue;
                }
                if b > 180 && r < 60 && g < 60 {
                    max_blue_x = Some(x);
                }
                if r > 180 && g < 60 && b < 60 {
                    min_red_x = Some(min_red_x.map_or(x, |m: u32| m.min(x)));
                    max_red_x = Some(x);
                }
                if g > 180 && r < 60 && b < 60 {
                    min_green_x = Some(min_green_x.map_or(x, |m: u32| m.min(x)));
                }
            }
            if let (Some(bx), Some(rx0), Some(rx1), Some(gx)) =
                (max_blue_x, min_red_x, max_red_x, min_green_x)
            {
                assert!(
                    bx < rx0,
                    "row {y}: blue back edge ({bx}) should be farther left than red front edge ({rx0})"
                );
                seam_rows.push((y, rx1, gx));
            }
        }
        assert!(
            !seam_rows.is_empty(),
            "expected at least one head row showing blue, red, and green"
        );
        // 取中间扫描行避开因俯仰角斜切导致的顶/底边三角形尖角
        let (mid_y, rx1, gx) = seam_rows[seam_rows.len() / 2];
        assert!(
            rx1 < gx && gx - rx1 <= 2,
            "mid row {mid_y}: red seam ({rx1}) should sit directly left of green front face ({gx})"
        );
    }

    #[test]
    fn outer_layer_grow_uses_minecraft_deformations() {
        let parts = build_parts(false, 4.0);
        let outers: Vec<&Part> = parts.iter().filter(|p| p.is_outer).collect();
        assert_eq!(outers.len(), 6);
        assert_eq!(outers[0].grow, 0.5, "head hat layer should grow by 0.5");
        for (idx, part) in outers.iter().enumerate().skip(1) {
            assert_eq!(
                part.grow, 0.25,
                "body/limb outer part #{idx} should grow by 0.25"
            );
        }
    }

    #[test]
    fn uv_clamping_prevents_neighbor_bleed() {
        let mut skin = Skin {
            width: 64,
            height: 64,
            rgba: vec![0u8; 64 * 64 * 4],
        };
        // 可见面涂绿
        fill_rect(&mut skin, 8, 0, 8, 8, [0, 255, 0, 255]); // Top
        fill_rect(&mut skin, 0, 8, 8, 8, [0, 255, 0, 255]); // Right
        fill_rect(&mut skin, 8, 8, 8, 8, [0, 255, 0, 255]); // Front
        // 背面/被剔除邻面涂洋红
        fill_rect(&mut skin, 16, 0, 8, 8, [255, 0, 255, 255]); // Bottom
        fill_rect(&mut skin, 16, 8, 8, 8, [255, 0, 255, 255]); // Left
        fill_rect(&mut skin, 24, 8, 8, 8, [255, 0, 255, 255]); // Back

        let p = render(&skin, 6.0).expect("render");
        let magenta_count = p
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0 && px[0] > 100 && px[2] > 100 && px[1] < 80)
            .count();
        assert_eq!(magenta_count, 0, "neighbor face leaked into visible head faces");
    }

    #[test]
    fn semi_transparent_outer_blends_over_inner() {
        let mut skin = Skin {
            width: 64,
            height: 64,
            rgba: vec![0u8; 64 * 64 * 4],
        };
        // 头内层正面纯红，外层正面 50% 半透明纯蓝
        fill_rect(&mut skin, 8, 8, 8, 8, [255, 0, 0, 255]);
        fill_rect(&mut skin, 40, 8, 8, 8, [0, 0, 255, 128]);

        let p = render(&skin, 6.0).expect("render");
        let blended = p
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] == 255 && px[0] > 80 && px[2] > 80)
            .count();
        assert!(
            blended > 50,
            "expected semi-transparent blue hat to blend over red head, got {blended} blended pixels"
        );
    }

    #[test]
    fn legacy_64x32_skin_renders() {
        let mut skin = Skin {
            width: 64,
            height: 32,
            rgba: vec![0u8; 64 * 32 * 4],
        };
        fill_rect(&mut skin, 0, 0, 64, 32, [100, 150, 200, 255]);
        let p = render(&skin, 4.0).expect("64x32 legacy skin should render");
        let opaque = p.rgba.as_chunks::<4>().0.iter().filter(|px| px[3] == 255).count();
        assert!(opaque > 500, "expected visible rendered legacy skin, got {opaque} pixels");
    }
}
