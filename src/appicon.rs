//! 应用图标：给**窗口 / 任务栏**用的那一路。
//!
//! 图标有**两条互不相干的路**，本项目两条都走，各管一件事：
//!
//! 1. **PE 资源**（资源管理器、任务栏固定项、「打开方式」列表看到的图标）
//!    —— 由 `build.rs` 把 `assets/221.ico` 编进 exe 的 `RT_GROUP_ICON`。
//!    不编进去的话，exe 在资源管理器里显示的是系统默认白板图标。
//! 2. **运行时窗口图标**（标题栏左上角、任务栏运行中窗口）
//!    —— 就是本模块，把 [`icon_data`] 交给 `ViewportBuilder::with_icon`。
//!
//! ## 为什么自己解析 ICO 容器，而不是用 `image` crate 的 ICO 解码器
//!
//! `assets/221.ico` 的 7 个尺寸档（16→256）**全部是 PNG 压缩帧**，不是
//! 传统的 BMP 帧。ICO 容器格式本身极其简单（6 字节目录头 + 每档 16 字节目录项
//! + 原始数据），手工解析只要几十行，而且能做到两件用通用解码器做不到的事：
//!
//! * **精确挑档**：直接按目录项里的宽高取指定尺寸那一档的字节，
//!   不依赖解码器「默认返回哪一帧」的隐含行为；
//! * **零依赖**：数据段本来就是 PNG，交给 `image` 的 PNG 解码器即可
//!   （`image` 本来就是项目依赖，PNG 解码能力已在 feature 里），
//!   不必为了一个图标再引一套 ICO/BMP 帧解析逻辑。
//!
//! 运行时用 64×64：它是 4 的倍数（`egui::IconData` 的要求），
//! 且能覆盖到 200% DPI 的任务栏尺寸。
//!
//! 取不到图标时返回 `None`，由调用方跳过 `with_icon` ——
//! 图标缺失不该让程序起不来。

use egui::IconData;

/// 运行时窗口图标使用的边长（取 ICO 内已有的 64×64 档）。
pub const SIZE: u32 = 64;

/// 与运行时同源的 ICO 文件（PE 资源另有一份拷贝，在 build.rs 里）。
const ICO: &[u8] = include_bytes!("../assets/221.ico");

/// 构造窗口图标。字节数对不上（资源被截断/替换）时返回 `None`，
/// 由调用方跳过 `with_icon`。
pub fn icon_data() -> Option<IconData> {
    let (w, h, png) = pick_frame(SIZE)?;
    // PNG 解码交给 image（PNG feature 已在 Cargo.toml 里启用）。
    // 用 DynamicImage::into_rgba8 统一成 RGBA8 —— winit/egui 要的就是这个格式。
    let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    if img.width() != w || img.height() != h {
        // 目录项声称的尺寸与实际像素对不上 ⇒ 数据被换过，别硬塞给 winit。
        return None;
    }
    Some(IconData {
        rgba: img.into_raw(),
        width: w,
        height: h,
    })
}

/// ICO 目录项：(宽, 高, 数据偏移, 数据长度)。宽/高为 0 表示 256。
fn entries() -> Vec<(u32, u32, usize, usize)> {
    if ICO.len() < 6 {
        return Vec::new();
    }
    let count = u16::from_le_bytes([ICO[4], ICO[5]]) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let b = 6 + i * 16;
        if b + 16 > ICO.len() {
            break;
        }
        let w = if ICO[b] == 0 { 256u32 } else { ICO[b] as u32 };
        let h = if ICO[b + 1] == 0 { 256u32 } else { ICO[b + 1] as u32 };
        let len = u32::from_le_bytes([ICO[b + 8], ICO[b + 9], ICO[b + 10], ICO[b + 11]]) as usize;
        let off = u32::from_le_bytes([ICO[b + 12], ICO[b + 13], ICO[b + 14], ICO[b + 15]]) as usize;
        out.push((w, h, off, len));
    }
    out
}

/// 取出指定边长那一档的 PNG 字节。
fn pick_frame(size: u32) -> Option<(u32, u32, Vec<u8>)> {
    for (w, h, off, len) in entries() {
        if w == size && h == size {
            let end = off.checked_add(len)?;
            if end > ICO.len() {
                return None;
            }
            let data = &ICO[off..end];
            // 本项目的 ICO 全是 PNG 帧；遇到非 PNG 就跳过这一档。
            if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
                continue;
            }
            return Some((w, h, data.to_vec()));
        }
    }
    None
}

/// 取某点的 RGBA（仅测试与诊断用）。
#[cfg(test)]
fn pixel(img: &image::RgbaImage, x: u32, y: u32) -> [u8; 4] {
    img.get_pixel(x, y).0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 解出图标（测试用），失败直接 panic。
    fn decoded() -> image::RgbaImage {
        let icon = icon_data().expect("图标数据应可用");
        image::RgbaImage::from_raw(icon.width, icon.height, icon.rgba)
            .expect("RGBA 长度应与宽高匹配")
    }

    /// egui / winit 会按像素格式直接拷，长度必须严丝合缝。
    #[test]
    fn runtime_blob_has_exact_size() {
        let icon = icon_data().expect("图标数据应可用");
        assert_eq!(icon.width, SIZE);
        assert_eq!(icon.height, SIZE);
        assert_eq!(icon.rgba.len(), icon.width as usize * icon.height as usize * 4);
    }

    /// ICO 容器本身的结构约束。写错了资源管理器会显示空白图标，
    /// 而这不会报错 —— 只能靠静态断言卡住。
    #[test]
    fn ico_header_is_well_formed() {
        assert_eq!(u16::from_le_bytes([ICO[0], ICO[1]]), 0, "reserved 必须为 0");
        assert_eq!(u16::from_le_bytes([ICO[2], ICO[3]]), 1, "type 必须是 1（icon）");
        let e = entries();
        assert_eq!(e.len(), 7, "本项目图标应有 7 个尺寸档");
        let sizes: Vec<u32> = e.iter().map(|(w, _, _, _)| *w).collect();
        assert_eq!(sizes, vec![16, 24, 32, 48, 64, 128, 256]);
    }

    /// 数据区必须首尾相接：既不能有空洞，也不能越界。
    #[test]
    fn ico_data_region_is_contiguous() {
        let e = entries();
        let mut cursor = 6 + 16 * e.len();
        for (w, _, off, len) in &e {
            assert_eq!(*off, cursor, "{w} 档的偏移应与前一项相接");
            assert!(off + len <= ICO.len(), "{w} 档越界");
            cursor = off + len;
        }
        assert_eq!(cursor, ICO.len(), "末尾应正好结束");
    }

    /// 每一档都必须是 PNG 帧（这是 build.rs 能直接吃这个 ico 的前提，
    /// 也是运行时能用 PNG 解码器取帧的前提）。
    #[test]
    fn every_frame_is_png() {
        for (w, _, off, len) in entries() {
            let data = &ICO[off..off + len];
            assert!(
                data.starts_with(b"\x89PNG\r\n\x1a\n"),
                "{w} 档应为 PNG 帧"
            );
        }
    }

    /// 图标真的画了东西：不能是全透明，也不能是一整块纯色。
    /// 全透明 / 全白的图标同样「非空」，但那是坏图标。
    #[test]
    fn icon_actually_has_content() {
        let img = decoded();
        let mut opaque = 0u32;
        let mut transparent = 0u32;
        let mut colors = std::collections::HashSet::new();
        for y in 0..img.height() {
            for x in 0..img.width() {
                let p = pixel(&img, x, y);
                if p[3] == 0 {
                    transparent += 1;
                } else {
                    opaque += 1;
                }
                colors.insert((p[0], p[1], p[2]));
            }
        }
        let total = img.width() * img.height();
        assert!(opaque > 0, "图标不应全透明");
        assert!(transparent > 0, "图标应有透明区域（圆角/留白），否则是实心方块");
        assert!(
            colors.len() > 4,
            "图标只有 {} 种颜色，太单调，很可能解码错了",
            colors.len()
        );
        assert!(opaque > total / 4, "不透明像素占比过小：{opaque}/{total}");
    }

    /// 运行时取的那一档必须确实存在，且尺寸对得上。
    #[test]
    fn picked_frame_is_64px() {
        let (w, h, png) = pick_frame(SIZE).expect("应有 64×64 档");
        assert_eq!((w, h), (64, 64));
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("PNG 应可解码")
            .into_rgba8();
        assert_eq!(decoded.width(), 64);
        assert_eq!(decoded.height(), 64);
    }

    /// 不存在的尺寸应当取不到，而不是 panic 或返回错帧。
    #[test]
    fn missing_size_returns_none() {
        assert!(pick_frame(33).is_none());
    }
}
