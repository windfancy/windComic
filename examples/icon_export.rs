//! 把 221.ico 的 64×64 帧导出成 PNG，便于肉眼确认图标长什么样。
//!
//! 用法：`cargo run --release --example icon_export`

use windComic::appicon;

fn main() {
    let Some(icon) = appicon::icon_data() else {
        eprintln!("图标解码失败");
        std::process::exit(1);
    };
    let img = image::RgbaImage::from_raw(icon.width, icon.height, icon.rgba)
        .expect("RGBA 长度应与宽高匹配");
    let out = std::env::temp_dir().join("windcomic_icon_64.png");
    img.save(&out).expect("保存 PNG 失败");
    println!("已导出：{}", out.display());
}
