//! windComic —— 轻量本地漫画阅读器
//!
//! 运行：直接双击打开后拖入文件，或在命令行传入文件路径。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// 同上：包名是 camelCase 的 windComic，压掉由此产生的 non_snake_case 告警。
#![allow(non_snake_case)]

use std::path::PathBuf;

use windComic::app::App;
use windComic::appicon;

fn main() -> eframe::Result<()> {
    let initial = std::env::args()
        .nth(1)
        .filter(|a| !a.starts_with('-'))
        .map(PathBuf::from);

    // 标题栏与任务栏的运行中窗口图标。取不到就不设 —— 图标缺失不该让程序起不来。
    // （exe 文件本身的图标走 PE 资源，见 build.rs 与 src/appicon.rs 的模块说明。）
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 860.0])
        .with_min_inner_size([520.0, 360.0])
        .with_drag_and_drop(true);
    if let Some(icon) = appicon::icon_data() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "windComic",
        options,
        Box::new(move |cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(App::new(initial)))
        }),
    )
}

/// 加载系统中文字体（不打包字体文件，保持程序体积）
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates: Vec<&str> = if cfg!(windows) {
        vec![
            "C:\\Windows\\Fonts\\msyh.ttc",
            "C:\\Windows\\Fonts\\msyhl.ttc",
            "C:\\Windows\\Fonts\\msyhsc.ttc",
            "C:\\Windows\\Fonts\\Deng.ttf",
            "C:\\Windows\\Fonts\\Dengb.ttf",
            "C:\\Windows\\Fonts\\simhei.ttf",
            "C:\\Windows\\Fonts\\simsun.ttc",
            "C:\\Windows\\Fonts\\simkai.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        vec![
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
            "/Library/Fonts/Arial Unicode.ttf",
        ]
    } else {
        vec![
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
        ]
    };

    for path in candidates {
        let Ok(bytes) = std::fs::read(path) else { continue };
        if !is_sfnt(&bytes) {
            continue;
        }
        fonts
            .font_data
            .insert("cjk".to_owned(), egui::FontData::from_owned(bytes));
        if let Some(list) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            list.push("cjk".to_owned());
        }
        if let Some(list) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            list.push("cjk".to_owned());
        }
        break;
    }
    ctx.set_fonts(fonts);

    let mut style = egui::Style::default();
    style
        .text_styles
        .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(20.0));
    ctx.set_style(style);
}

fn is_sfnt(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    let tag = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    matches!(tag, 0x0001_0000 | 0x7472_7565 | 0x7474_6366 | 0x4F54_544F)
}
