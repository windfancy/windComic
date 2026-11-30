//! 运行时窗口图标的实证检查：真的把 221.ico 解成 egui::IconData，
//! 并把 64×64 的像素打印成一张字符画，肉眼确认「图确实画上了」。
//!
//! 用法：`cargo run --release --example icon_probe`

use windComic::appicon;

fn main() {
    let Some(icon) = appicon::icon_data() else {
        eprintln!("图标解码失败：icon_data() 返回 None");
        std::process::exit(1);
    };
    println!(
        "图标尺寸 {}×{}，RGBA 长度 {}（应为 {}）",
        icon.width,
        icon.height,
        icon.rgba.len(),
        icon.width as usize * icon.height as usize * 4
    );

    // 统计：透明 / 不透明 / 不同颜色数
    let mut opaque = 0usize;
    let mut transparent = 0usize;
    let mut colors = std::collections::HashSet::new();
    for px in icon.rgba.as_chunks::<4>().0 {
        if px[3] == 0 {
            transparent += 1;
        } else {
            opaque += 1;
        }
        colors.insert((px[0], px[1], px[2]));
    }
    println!(
        "不透明像素 {opaque}，透明像素 {transparent}，不同颜色 {} 种",
        colors.len()
    );

    // 字符画：按亮度把 64×64 缩到 32×16
    println!("\n图标预览（每字符 = 2×4 像素）：");
    let ramp = [' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];
    for oy in 0..16 {
        let mut line = String::new();
        for ox in 0..32 {
            let mut sum = 0u32;
            let mut n = 0u32;
            for dy in 0..4 {
                for dx in 0..2 {
                    let x = ox * 2 + dx;
                    let y = oy * 4 + dy;
                    let i = (y as usize * icon.width as usize + x as usize) * 4;
                    let p = &icon.rgba[i..i + 4];
                    let lum = (p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10;
                    // 透明像素当作背景（空格）
                    let lum = if p[3] == 0 { 0 } else { lum.min(255) };
                    sum += lum;
                    n += 1;
                }
            }
            let lum = sum / n;
            let idx = (lum * (ramp.len() as u32 - 1)) / 255;
            line.push(ramp[idx as usize]);
        }
        println!("|{line}|");
    }
}
