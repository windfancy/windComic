//! 主界面：中文 UI、单页/双页/连续滚动、缩放平移、缩略图、书签、夜间模式。

use std::path::{Path, PathBuf};

use eframe::egui;
use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use crate::cache::Loader;
use crate::config::{Config, ViewMode};
use crate::convert::SourceFormat;
use crate::convert_ui::ConvertUi;

#[derive(Clone, Copy, PartialEq)]
pub enum Zoom {
    Fit,
    Width,
    Height,
    Original,
    Free(f32),
}

enum Action {
    None,
    Next,
    Prev,
    First,
    Last,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    ZoomOriginal,
    ToggleDouble,
    ToggleManga,
    ToggleContinuous,
    Rotate,
    ToggleThumbs,
    ToggleBookmark,
    ToggleFullscreen,
    ToggleUi,
    ToggleNight,
    Open,
    Close,
    Esc,
}

pub struct App {
    loader: Option<Loader>,
    cur: usize,
    current_path: Option<String>,
    config: Config,
    status: String,
    dirty: bool,
    last_save: f64,
    pending_open: Option<PathBuf>,
    initial: Option<PathBuf>,
    show_settings: bool,
    show_recent: bool,
    show_bookmarks: bool,
    show_thumbs: bool,
    pan: Vec2,
    scroll_y: f32,
    zoom: Zoom,
    ui_hidden: bool,
    fullscreen: bool,
    night: bool,
    rotation: u8,
    wheel_accum: f32,
    /// 缩略图栏已经对齐到哪一页。`None` 表示还没对齐过（刚打开书）。
    ///
    /// 只在当前页变化时把缩略图栏滚到对应行；用户手动滚动缩略图不改变
    /// 当前页，所以不会被反复拉回。
    thumb_follow: Option<usize>,
    /// 格式转换窗口与设置（PDF/EPUB/PDG/DjVu → CBZ）
    convert_ui: ConvertUi,
}

impl App {
    pub fn new(initial: Option<PathBuf>) -> Self {
        let config = Config::load();
        Self {
            loader: None,
            cur: 0,
            current_path: None,
            config,
            status: String::new(),
            dirty: false,
            last_save: 0.0,
            pending_open: None,
            initial,
            show_settings: false,
            show_recent: false,
            show_bookmarks: false,
            show_thumbs: true,
            pan: Vec2::ZERO,
            scroll_y: 0.0,
            zoom: Zoom::Fit,
            ui_hidden: false,
            fullscreen: false,
            night: false,
            rotation: 0,
            wheel_accum: 0.0,
            thumb_follow: None,
            convert_ui: ConvertUi::default(),
        }
    }

    fn bg(&self) -> Color32 {
        if self.night {
            Color32::from_gray(16)
        } else {
            Color32::from_gray(38)
        }
    }

    fn page_count(&self) -> usize {
        self.loader.as_ref().map(|l| l.page_count).unwrap_or(0)
    }

    fn open_path(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.status = format!("正在打开：{}", path.display());
        match Loader::open(&path) {
            Ok(mut l) => {
                l.set_capacity_mb(self.config.settings.cache_mb);
                let count = l.page_count;
                let key = path.to_string_lossy().to_string();
                let last = self
                    .config
                    .last_page(&key)
                    .unwrap_or(0)
                    .min(count.saturating_sub(1));
                let title = l.meta.title.clone();
                self.loader = Some(l);
                self.cur = last;
                self.current_path = Some(key.clone());
                self.pan = Vec2::ZERO;
                self.scroll_y = 0.0;
                // 新书：让缩略图栏对齐到上次读到的那一页
                self.thumb_follow = None;
                self.config.touch_recent(&key, last);
                self.dirty = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "{} — windComic",
                    title
                )));
                self.status = format!("{} · 共 {} 页", title, count);
            }
            Err(e) => {
                self.status = format!("打开失败：{}", e);
            }
        }
    }

    fn close_book(&mut self, ctx: &egui::Context) {
        self.loader = None;
        self.current_path = None;
        self.cur = 0;
        self.thumb_follow = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("windComic".to_string()));
        self.status = "已关闭".to_string();
    }

    fn goto(&mut self, page: usize) {
        let max = self.page_count().saturating_sub(1);
        let page = page.min(max);
        if page == self.cur {
            return;
        }
        self.cur = page;
        self.pan = Vec2::ZERO;
        self.dirty = true;
        if let Some(key) = self.current_path.clone() {
            self.config.touch_recent(&key, page);
        }
    }

    fn step(&mut self, dir: isize) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        let stride = if self.config.settings.view_mode == ViewMode::Double {
            2
        } else {
            1
        };
        let next = self.cur as isize + dir * stride;
        self.goto(next.clamp(0, count as isize - 1) as usize);
    }

    fn pick_file(&mut self) {
        let picked = rfd::FileDialog::new()
            .add_filter(
                "漫画与图片",
                &[
                    "cbz", "zip", "cb7", "7z", "pdf", "mobi", "epub", "cbr", "rar", "jpg",
                    "jpeg", "png", "webp", "bmp",
                ],
            )
            .pick_file();
        if let Some(p) = picked {
            self.pending_open = Some(p);
        }
    }

    fn pick_dir(&mut self) {
        if let Some(p) = rfd::FileDialog::new().pick_folder() {
            self.pending_open = Some(p);
        }
    }

    /// 选一个待转换的源文件，把转换窗口带出来并预填输出路径
    fn pick_convert(&mut self, fmt: SourceFormat) {
        let exts = fmt.extensions();
        if let Some(p) = rfd::FileDialog::new()
            .add_filter(fmt.label(), exts)
            .pick_file()
        {
            self.convert_ui.open(p, &self.config.convert);
        }
    }

    fn display_size(&self, tex: Vec2, avail: Vec2) -> Vec2 {
        let scale = match self.zoom {
            Zoom::Fit => (avail.x / tex.x.max(1.0)).min(avail.y / tex.y.max(1.0)),
            Zoom::Width => avail.x / tex.x.max(1.0),
            Zoom::Height => avail.y / tex.y.max(1.0),
            Zoom::Original => 1.0,
            Zoom::Free(f) => f,
        };
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        Vec2::new(tex.x * scale, tex.y * scale)
    }

    // ---------------------------------------------------------------- UI

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("打开").clicked() {
                    self.pick_file();
                }
                ui.menu_button("打开文件夹/最近", |ui| {
                    if ui.button("打开文件夹…").clicked() {
                        self.pick_dir();
                        ui.close_menu();
                    }
                    ui.separator();
                    let recent: Vec<(String, usize)> = self
                        .config
                        .recent
                        .iter()
                        .map(|r| (r.path.clone(), r.page))
                        .collect();
                    if recent.is_empty() {
                        ui.label("（暂无记录）");
                    }
                    for (path, page) in recent {
                        let name = Path::new(&path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.clone());
                        if ui.button(format!("{}（第 {} 页）", name, page + 1)).clicked() {
                            self.pending_open = Some(PathBuf::from(path));
                            ui.close_menu();
                        }
                    }
                });
                if ui.button("关闭").clicked() {
                    self.close_book(ctx);
                }
                ui.menu_button("格式转换", |ui| {
                    for fmt in [
                        SourceFormat::Pdf,
                        SourceFormat::Epub,
                        SourceFormat::Mobi,
                        SourceFormat::Pdg,
                        SourceFormat::DjVu,
                    ] {
                        let label = format!("{} → CBZ…", fmt.label());
                        if ui.button(label).clicked() {
                            self.pick_convert(fmt);
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    if ui.button("转换设置…").clicked() {
                        self.convert_ui.open_settings(&self.config.convert);
                        ui.close_menu();
                    }
                });
                ui.separator();

                let mut mode = self.config.settings.view_mode;
                ui.selectable_value(&mut mode, ViewMode::Single, "单页");
                ui.selectable_value(&mut mode, ViewMode::Double, "双页");
                ui.selectable_value(&mut mode, ViewMode::Continuous, "连续");
                if mode != self.config.settings.view_mode {
                    self.config.settings.view_mode = mode;
                    self.scroll_y = 0.0;
                    self.dirty = true;
                }
                ui.checkbox(&mut self.config.settings.manga_order, "从右往左");
                ui.separator();
                if ui.button("旋转").clicked() {
                    self.rotation = (self.rotation + 1) % 4;
                }
                ui.toggle_value(&mut self.night, "夜间");
                ui.toggle_value(&mut self.show_thumbs, "缩略图");
                if ui.button("书签").clicked() {
                    self.show_bookmarks = true;
                }
                if ui.button("设置").clicked() {
                    self.show_settings = true;
                }
                if ui
                    .button(if self.fullscreen { "退出全屏" } else { "全屏" })
                    .clicked()
                {
                    self.fullscreen = !self.fullscreen;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                }
            });
        });
    }

    fn thumb_panel(&mut self, ctx: &egui::Context) {
        let width = self.config.settings.thumb_width.clamp(80.0, 420.0);
        let mut jump: Option<usize> = None;
        // 只在当前页变化时对齐一次，之后把滚动位置交还给用户。
        let follow = self.thumb_follow != Some(self.cur);
        egui::SidePanel::left("thumbs")
            .resizable(true)
            .default_width(width)
            .show(ctx, |ui| {
                let Some(loader) = self.loader.as_mut() else {
                    return;
                };
                let count = loader.page_count;
                let rotation = self.rotation;
                let night = self.night;
                let cur = self.cur;
                // 行高按面板当前实际宽度推算，用户拖动改变栏宽后布局依然吻合。
                let row_h = ui.available_width().max(40.0) * 1.45 + 8.0;
                let viewport_h = ui.available_height().max(row_h);
                let mut area = egui::ScrollArea::vertical().auto_shrink([false; 2]);
                if follow {
                    // `show_rows` 是按固定行高布局的：第 i 行顶端就是 `i * row_h`，
                    // 因此目标偏移可以直接算出来，不必等该行渲染出 rect 再滚过去
                    // （当前页在视口外时它根本不会被渲染）。
                    area = area.vertical_scroll_offset(thumb_scroll_offset(
                        cur, count, row_h, viewport_h,
                    ));
                }
                area.show_rows(ui, row_h, count, |ui, range| {
                    let row_w = ui.available_width().max(40.0);
                    for i in range {
                        let info = loader.thumb(i).map(|t| (t.id(), t.size_vec2()));
                        match info {
                            Some((id, size)) => {
                                let h = (row_w * (size.y / size.x.max(1.0))).max(20.0);
                                let img = egui::Image::new(egui::ImageSource::Texture(
                                    egui::load::SizedTexture::new(id, Vec2::new(row_w, h)),
                                ))
                                .sense(Sense::click());
                                let resp = ui.add(img);
                                if i == cur {
                                    ui.painter().rect_stroke(
                                        resp.rect,
                                        egui::Rounding::same(2.0),
                                        Stroke::new(2.0_f32, Color32::from_rgb(70, 150, 255)),
                                    );
                                }
                                if resp.clicked() {
                                    jump = Some(i);
                                }
                            }
                            None => {
                                loader.request_thumb(i, rotation, night);
                                ui.allocate_space(Vec2::new(row_w, row_w * 1.4));
                            }
                        }
                        ui.add_space(4.0);
                    }
                });
            });
        if let Some(p) = jump {
            self.goto(p);
        }
        self.thumb_follow = Some(self.cur);
    }

    fn bottom_bar(&mut self, ctx: &egui::Context) {
        let count = self.page_count();
        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("◀ 上一页").clicked() {
                    self.step(-1);
                }
                if ui.button("下一页 ▶").clicked() {
                    self.step(1);
                }
                if count > 0 {
                    let mut page = self.cur + 1;
                    if ui
                        .add(
                            egui::DragValue::new(&mut page)
                                .range(1..=count)
                                .suffix(format!(" / {} 页", count)),
                        )
                        .changed()
                    {
                        self.goto(page - 1);
                    }
                    let mut f = self.cur as f32;
                    if ui
                        .add(
                            egui::Slider::new(&mut f, 0.0..=(count - 1) as f32)
                                .show_value(false)
                                .trailing_fill(true),
                        )
                        .changed()
                    {
                        self.goto(f as usize);
                    }
                }
                ui.separator();
                ui.label(&self.status);
                if let Some(l) = &self.loader {
                    ui.label(format!(
                        "缓存 {:.0} MB",
                        l.cached_bytes() as f32 / 1024.0 / 1024.0
                    ));
                }
            });
        });
    }

    fn center(&mut self, ui: &mut egui::Ui) {
        let avail = ui.available_rect_before_wrap();
        if self.loader.is_none() {
            self.welcome(ui, avail);
            return;
        }
        let downsample = self.config.settings.downsample;
        let dpr = ui.ctx().pixels_per_point();
        let target_w = if downsample {
            (avail.width() * dpr).max(320.0) as u32
        } else {
            0
        };
        match self.config.settings.view_mode {
            ViewMode::Continuous => self.draw_continuous(ui, avail, target_w),
            _ => self.draw_paged(ui, avail, target_w),
        }
    }

    fn welcome(&mut self, ui: &mut egui::Ui, avail: Rect) {
        ui.centered_and_justified(|ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(avail.height() * 0.2);
                ui.heading("windComic");
                ui.add_space(12.0);
                ui.label("把漫画文件拖到窗口里，或点击下面的按钮");
                ui.label("支持 CBZ / ZIP / CB7 / 7Z / PDF / MOBI / EPUB / CBR / 图片文件夹");
                ui.add_space(16.0);
                if ui.button("打开文件…").clicked() {
                    self.pick_file();
                }
                ui.add_space(6.0);
                if ui
                    .small("快捷键：← → 翻页 ｜ Ctrl+滚轮 缩放 ｜ D 双页 ｜ F 全屏 ｜ Tab 隐藏界面")
                    .clicked()
                {}
            });
        });
    }

    fn draw_paged(&mut self, ui: &mut egui::Ui, avail: Rect, target_w: u32) {
        let rotation = self.rotation;
        let night = self.night;
        let double = self.config.settings.view_mode == ViewMode::Double;
        let manga = self.config.settings.manga_order;
        let first_alone = self.config.settings.first_page_alone;
        let count = self.page_count();
        {
            let Some(loader) = self.loader.as_mut() else { return };
            if self.cur >= count && count > 0 {
                self.cur = count - 1;
            }
            let pages = visible_pages(self.cur, count, double, manga, first_alone);
            for p in pages.iter() {
                loader.request_main(*p, target_w, rotation, night);
            }
            let stride = pages.len().max(1);
            for d in 1..=2usize {
                let n = self.cur + stride * d;
                if n < count {
                    loader.prefetch(n, target_w, rotation, night);
                }
                if self.cur >= d {
                    loader.prefetch(self.cur - d, target_w, rotation, night);
                }
            }
            let mut items = Vec::new();
            for p in pages.iter() {
                if let Some(t) = loader.texture(*p) {
                    items.push((t.id(), t.size_vec2()));
                }
            }
            let loading = items.is_empty();

            if loading {
                ui.painter().text(
                    avail.center(),
                    Align2::CENTER_CENTER,
                    "加载中…",
                    FontId::proportional(18.0),
                    Color32::from_gray(200),
                );
            } else {
                let mut sizes = Vec::new();
                for (_, s) in &items {
                    sizes.push(self.display_size(*s, avail.size()));
                }
                let gap = 8.0;
                let total_w =
                    sizes.iter().map(|s| s.x).sum::<f32>() + gap * (sizes.len() - 1) as f32;
                let mut x = avail.center().x - total_w / 2.0 + self.pan.x;
                let painter = ui.painter();
                for ((id, _), size) in items.iter().zip(sizes) {
                    let rect = Rect::from_min_size(
                        Pos2::new(x, avail.center().y - size.y / 2.0 + self.pan.y),
                        size,
                    );
                    painter.image(
                        *id,
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    x += size.x + gap;
                }
            }
        }

        let resp = ui.allocate_rect(avail, Sense::click_and_drag());
        if resp.dragged() {
            self.pan += resp.drag_delta();
        }
        if resp.double_clicked() {
            self.zoom = if self.zoom == Zoom::Original {
                Zoom::Fit
            } else {
                Zoom::Original
            };
        }
        if resp.hovered() {
            let delta = ui.input(|i| i.smooth_scroll_delta.y);
            let ctrl = ui.input(|i| i.modifiers.ctrl);
            if delta != 0.0 && count > 0 {
                if ctrl {
                    let factor = if delta > 0.0 { 1.12 } else { 0.89 };
                    let base = match self.zoom {
                        Zoom::Free(f) => f,
                        _ => 1.0,
                    };
                    self.zoom = Zoom::Free((base * factor).clamp(0.1, 8.0));
                } else {
                    // egui 的滚动量约定：向下滚滚轮时 `scroll_delta.y` 为负（
                    // ScrollArea 内部即 `scroll_delta < 0` 判为向下、offset 增大）。
                    // 阅读习惯是「向下滚 = 往后翻 = 页码增大」，故此处取反。
                    self.wheel_accum += delta;
                    if self.wheel_accum.abs() > 40.0 {
                        let dir = wheel_dir(self.wheel_accum);
                        self.wheel_accum = 0.0;
                        self.step(dir);
                    }
                }
            }
        }
    }

    fn draw_continuous(&mut self, ui: &mut egui::Ui, avail: Rect, target_w: u32) {
        let rotation = self.rotation;
        let night = self.night;
        let count = self.page_count();
        if count == 0 {
            return;
        }
        let width = avail.width();
        let ratio = self.avg_ratio();
        let mut layout: Vec<(usize, f32, f32)> = Vec::with_capacity(count);
        let mut y = 0.0;
        {
            let Some(loader) = self.loader.as_ref() else { return };
            for i in 0..count {
                let (w, h) = loader.sizes.get(&i).copied().unwrap_or((1000, 1400));
                let h_disp = (width * (h as f32 / w.max(1) as f32)).max(width * ratio * 0.2);
                layout.push((i, y, h_disp));
                y += h_disp + 8.0;
            }
        }
        let total = y;
        let max_scroll = (total - avail.height()).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);

        {
            let Some(loader) = self.loader.as_mut() else { return };
            for (i, py, ph) in layout.iter() {
                if *py + *ph < self.scroll_y - 600.0 || *py > self.scroll_y + avail.height() + 600.0
                {
                    continue;
                }
                loader.request_main(*i, target_w, rotation, night);
            }
        }

        let painter = ui.painter();
        {
            let Some(loader) = self.loader.as_ref() else { return };
            for (i, py, ph) in layout.iter() {
                let top = avail.min.y + (*py - self.scroll_y);
                if top + *ph < avail.min.y || top > avail.max.y {
                    continue;
                }
                if let Some(t) = loader.texture(*i) {
                    painter.image(
                        t.id(),
                        Rect::from_min_size(Pos2::new(avail.min.x, top), Vec2::new(width, *ph)),
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
            }
        }

        let resp = ui.allocate_rect(avail, Sense::click_and_drag());
        if resp.hovered() {
            let delta = ui.input(|i| i.smooth_scroll_delta.y);
            if delta != 0.0 {
                self.scroll_y = (self.scroll_y - delta).clamp(0.0, max_scroll);
                // 滚动位置对应的页码，用于底部显示
                let mut page = 0usize;
                for (i, py, ph) in layout.iter() {
                    if *py + *ph > self.scroll_y + 4.0 {
                        page = *i;
                        break;
                    }
                }
                if page != self.cur {
                    self.cur = page;
                    if let Some(key) = self.current_path.clone() {
                        self.config.touch_recent(&key, page);
                        self.dirty = true;
                    }
                }
            }
        }
    }

    fn avg_ratio(&self) -> f32 {
        let Some(loader) = self.loader.as_ref() else {
            return 0.7;
        };
        let mut sum = 0.0f32;
        let mut n = 0.0f32;
        for (_, (w, h)) in loader.sizes.iter().take(12) {
            if *w > 0 {
                sum += *h as f32 / *w as f32;
                n += 1.0;
            }
        }
        if n > 0.0 {
            sum / n
        } else {
            0.7
        }
    }

    fn windows(&mut self, ctx: &egui::Context) {
        // 设置
        let mut open = self.show_settings;
        // 打开设置窗口时不能无脑标脏：那样每 2 秒就会把未改动的配置写回磁盘。
        // 先快照，窗口关闭后对比，只有真的改动才触发持久化。
        let before = self.config.settings.clone();
        egui::Window::new("设置")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let mut mode = self.config.settings.view_mode;
                ui.horizontal(|ui| {
                    ui.label("视图");
                    ui.selectable_value(&mut mode, ViewMode::Single, "单页");
                    ui.selectable_value(&mut mode, ViewMode::Double, "双页");
                    ui.selectable_value(&mut mode, ViewMode::Continuous, "连续");
                });
                self.config.settings.view_mode = mode;
                ui.checkbox(
                    &mut self.config.settings.manga_order,
                    "日漫顺序：从右往左翻页",
                );
                ui.checkbox(
                    &mut self.config.settings.first_page_alone,
                    "双页模式下首页单独显示",
                );
                ui.checkbox(
                    &mut self.config.settings.downsample,
                    "按窗口宽度解码（关闭则用原图质量，更占内存）",
                );
                let mut mb = self.config.settings.cache_mb as f32;
                ui.add(
                    egui::Slider::new(&mut mb, 64.0..=2048.0)
                        .step_by(64.0)
                        .text("缓存上限 (MB)"),
                );
                self.config.settings.cache_mb = mb as usize;
                let mut tw = self.config.settings.thumb_width;
                ui.add(egui::Slider::new(&mut tw, 90.0..=300.0).text("缩略图栏宽度"));
                self.config.settings.thumb_width = tw;
                if ui.button("恢复默认").clicked() {
                    self.config.settings = Default::default();
                }
            });
        self.show_settings = open;
        if self.config.settings != before {
            self.dirty = true;
        }

        // 书签
        let mut open = self.show_bookmarks;
        let mut jump: Option<usize> = None;
        let path = self.current_path.clone().unwrap_or_default();
        egui::Window::new("书签")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let marks = self.config.bookmarks_of(&path);
                if marks.is_empty() {
                    ui.label("本书还没有书签。按 B 键在当前页添加。");
                }
                for p in marks {
                    ui.horizontal(|ui| {
                        if ui.button(format!("第 {} 页", p + 1)).clicked() {
                            jump = Some(p);
                        }
                        if ui.small_button("删除").clicked() {
                            self.config.toggle_bookmark(&path, p);
                            self.dirty = true;
                        }
                    });
                }
            });
        self.show_bookmarks = open;
        if let Some(p) = jump {
            self.goto(p);
        }
        let _ = self.show_recent;
    }

    // ---------------------------------------------------------------- 输入

    fn handle_drop(&mut self, ctx: &egui::Context) {
        let files: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(p) = files.into_iter().next() {
            self.pending_open = Some(p);
        }
    }

    fn collect_actions(&self, ctx: &egui::Context) -> Vec<Action> {
        let mut out = Vec::new();
        ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            let pressed = |k: egui::Key| i.key_pressed(k);
            if ctrl && pressed(egui::Key::O) {
                out.push(Action::Open);
            }
            if ctrl && pressed(egui::Key::W) {
                out.push(Action::Close);
            }
            if ctrl && pressed(egui::Key::Num0) {
                out.push(Action::ZoomFit);
            }
            if ctrl && pressed(egui::Key::Num1) {
                out.push(Action::ZoomOriginal);
            }
            if pressed(egui::Key::ArrowRight) || pressed(egui::Key::PageDown) {
                out.push(Action::Next);
            }
            if pressed(egui::Key::ArrowLeft) || pressed(egui::Key::PageUp) {
                out.push(Action::Prev);
            }
            if pressed(egui::Key::Space) {
                out.push(Action::Next);
            }
            if pressed(egui::Key::Home) {
                out.push(Action::First);
            }
            if pressed(egui::Key::End) {
                out.push(Action::Last);
            }
            if pressed(egui::Key::Plus) || pressed(egui::Key::Equals) {
                out.push(Action::ZoomIn);
            }
            if pressed(egui::Key::Minus) {
                out.push(Action::ZoomOut);
            }
            if pressed(egui::Key::D) {
                out.push(Action::ToggleDouble);
            }
            if pressed(egui::Key::M) {
                out.push(Action::ToggleManga);
            }
            if pressed(egui::Key::S) {
                out.push(Action::ToggleContinuous);
            }
            if pressed(egui::Key::R) {
                out.push(Action::Rotate);
            }
            if pressed(egui::Key::T) {
                out.push(Action::ToggleThumbs);
            }
            if pressed(egui::Key::B) {
                out.push(Action::ToggleBookmark);
            }
            if pressed(egui::Key::N) {
                out.push(Action::ToggleNight);
            }
            if pressed(egui::Key::F) || pressed(egui::Key::F11) {
                out.push(Action::ToggleFullscreen);
            }
            if pressed(egui::Key::Tab) {
                out.push(Action::ToggleUi);
            }
            if pressed(egui::Key::Escape) {
                out.push(Action::Esc);
            }
        });
        if out.is_empty() {
            out.push(Action::None);
        }
        out
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let actions = self.collect_actions(ctx);
        for a in actions {
            match a {
                Action::None => {}
                Action::Next => self.step(1),
                Action::Prev => self.step(-1),
                Action::First => self.goto(0),
                Action::Last => self.goto(self.page_count().saturating_sub(1)),
                Action::ZoomIn => {
                    let base = match self.zoom {
                        Zoom::Free(f) => f,
                        _ => 1.0,
                    };
                    self.zoom = Zoom::Free((base * 1.2).clamp(0.1, 8.0));
                }
                Action::ZoomOut => {
                    let base = match self.zoom {
                        Zoom::Free(f) => f,
                        _ => 1.0,
                    };
                    self.zoom = Zoom::Free((base / 1.2).clamp(0.1, 8.0));
                }
                Action::ZoomFit => self.zoom = Zoom::Fit,
                Action::ZoomOriginal => self.zoom = Zoom::Original,
                Action::ToggleDouble => {
                    self.config.settings.view_mode = if self.config.settings.view_mode
                        == ViewMode::Double
                    {
                        ViewMode::Single
                    } else {
                        ViewMode::Double
                    };
                    self.dirty = true;
                }
                Action::ToggleManga => {
                    self.config.settings.manga_order = !self.config.settings.manga_order;
                    self.dirty = true;
                }
                Action::ToggleContinuous => {
                    self.config.settings.view_mode = if self.config.settings.view_mode
                        == ViewMode::Continuous
                    {
                        ViewMode::Single
                    } else {
                        ViewMode::Continuous
                    };
                    self.scroll_y = 0.0;
                    self.dirty = true;
                }
                Action::Rotate => self.rotation = (self.rotation + 1) % 4,
                Action::ToggleThumbs => self.show_thumbs = !self.show_thumbs,
                Action::ToggleNight => self.night = !self.night,
                Action::ToggleFullscreen => {
                    self.fullscreen = !self.fullscreen;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
                }
                Action::ToggleUi => self.ui_hidden = !self.ui_hidden,
                Action::ToggleBookmark => {
                    if let Some(key) = self.current_path.clone() {
                        let added = self.config.toggle_bookmark(&key, self.cur);
                        self.dirty = true;
                        self.status = if added {
                            format!("已添加书签：第 {} 页", self.cur + 1)
                        } else {
                            format!("已移除书签：第 {} 页", self.cur + 1)
                        };
                    }
                }
                Action::Open => self.pick_file(),
                Action::Close => self.close_book(ctx),
                Action::Esc => {
                    if self.fullscreen {
                        self.fullscreen = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    } else {
                        self.show_settings = false;
                        self.show_bookmarks = false;
                    }
                }
            }
        }
    }

    fn maybe_save(&mut self, ctx: &egui::Context) {
        if !self.dirty {
            return;
        }
        let now = ctx.input(|i| i.time);
        if now - self.last_save < 2.0 {
            return;
        }
        let size = ctx.input(|i| i.screen_rect.size());
        if size.x > 100.0 && size.y > 100.0 {
            self.config.settings.window = (size.x, size.y);
        }
        self.config.save();
        self.dirty = false;
        self.last_save = now;
    }
}

/// 把缩略图栏的第 `cur` 行滚到视口中间所需的滚动偏移。
///
/// `show_rows` 按固定行高布局，第 i 行顶端即 `i * row_h`，所以偏移可以直接算；
/// 结果夹在 `[0, 内容总高 - 视口高]` 内，首页和末页都不会滚出边界。
fn thumb_scroll_offset(cur: usize, count: usize, row_h: f32, viewport_h: f32) -> f32 {
    let centered = cur as f32 * row_h - (viewport_h - row_h) / 2.0;
    let max_offset = (count as f32 * row_h - viewport_h).max(0.0);
    centered.clamp(0.0, max_offset)
}

/// 滚轮累计量换算成翻页方向（`+1` 往后翻，`-1` 往前翻）。
///
/// egui 约定：向下滚滚轮时 `scroll_delta.y` 为负（ScrollArea 内部即以
/// `scroll_delta < 0` 判为向下）。而阅读习惯是「向下滚 = 往后翻 = 页码增大」，
/// 所以这里取反。
fn wheel_dir(accum: f32) -> isize {
    if accum < 0.0 {
        1
    } else {
        -1
    }
}

/// 双页模式下当前应显示哪些页（日漫顺序时右页在左）
fn visible_pages(
    cur: usize,
    count: usize,
    double: bool,
    manga: bool,
    first_alone: bool,
) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    let cur = cur.min(count - 1);
    if !double || (cur == 0 && first_alone) || cur + 1 >= count {
        return vec![cur];
    }
    if manga {
        vec![cur + 1, cur]
    } else {
        vec![cur, cur + 1]
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(p) = self.initial.take() {
            self.open_path(ctx, p);
        }
        if let Some(p) = self.pending_open.take() {
            self.open_path(ctx, p);
        }
        self.handle_drop(ctx);
        self.handle_keys(ctx);
        if let Some(l) = &mut self.loader {
            l.update(ctx);
        }
        if !self.ui_hidden {
            self.top_bar(ctx);
            if self.show_thumbs && self.loader.is_some() {
                self.thumb_panel(ctx);
            }
            self.bottom_bar(ctx);
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(self.bg()))
            .show(ctx, |ui| self.center(ui));
        self.windows(ctx);
        // 转换窗口：先收后台消息，再画窗口
        self.convert_ui.poll();
        if let Some(p) = self.convert_ui.take_open() {
            self.pending_open = Some(p);
        }
        self.convert_windows(ctx);
        // 后台在跑时保持重绘，否则进度条不动
        if self.convert_ui.running() {
            ctx.request_repaint();
        }
        self.maybe_save(ctx);
    }
}

impl App {
    fn convert_windows(&mut self, ctx: &egui::Context) {
        self.convert_ui.window(ctx, &self.config.convert);
        if self.convert_ui
            .settings_window(ctx, &mut self.config.convert)
        {
            self.dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 单页只显示当前页() {
        assert_eq!(visible_pages(3, 100, false, false, true), vec![3]);
    }

    #[test]
    fn 双页左开顺序() {
        assert_eq!(visible_pages(2, 100, true, false, true), vec![2, 3]);
    }

    #[test]
    fn 双页日漫顺序右页在左() {
        assert_eq!(visible_pages(2, 100, true, true, true), vec![3, 2]);
    }

    #[test]
    fn 首页单独显示() {
        assert_eq!(visible_pages(0, 100, true, false, true), vec![0]);
        assert_eq!(visible_pages(0, 100, true, false, false), vec![0, 1]);
    }

    #[test]
    fn 末页不越界() {
        assert_eq!(visible_pages(99, 100, true, false, true), vec![99]);
    }

    #[test]
    fn 向下滚滚轮往后翻页() {
        // egui 向下滚时滚动量为负
        assert_eq!(wheel_dir(-50.0), 1);
    }

    #[test]
    fn 向上滚滚轮往前翻页() {
        assert_eq!(wheel_dir(50.0), -1);
    }

    #[test]
    fn 缩略图对齐首页不产生负偏移() {
        assert_eq!(thumb_scroll_offset(0, 100, 100.0, 600.0), 0.0);
    }

    #[test]
    fn 缩略图对齐末页夹在最大偏移内() {
        // 内容总高 100*100 = 10000，视口 600 → 最大偏移 9400
        assert_eq!(thumb_scroll_offset(99, 100, 100.0, 600.0), 9400.0);
    }

    #[test]
    fn 缩略图对齐中间页居中() {
        // 第 10 行顶端 1000，视口 600、行高 100 → 1000 - 250 = 750
        assert_eq!(thumb_scroll_offset(10, 100, 100.0, 600.0), 750.0);
    }
}
