//! 格式转换的界面：转换窗口 + 转换设置窗口。
//!
//! 只负责「收集参数 + 展示进度」，真正的转换在后台线程（见 [`crate::convert`]），
//! UI 线程每帧拉一次消息，因此几百页的书也不会卡界面。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use eframe::egui;

use crate::convert::{
    ConvMsg, ConvertConfig, ConvertSummary, OutImage, SourceFormat, ZipLevel, default_output,
    find_tool, spawn_convert,
};

struct Job {
    rx: Receiver<ConvMsg>,
    cancel: Arc<AtomicBool>,
}

/// 设置窗口里的路径都先用 `String` 编辑，收尾时写回 `ConvertConfig`。
struct SettingsForm {
    temp: String,
    out_dir: String,
    pdg_tool: String,
    pdg_args: String,
    djvu_tool: String,
    djvu_args: String,
}

pub struct ConvertUi {
    pub show: bool,
    pub show_settings: bool,

    src: String,
    out: String,

    job: Option<Job>,
    phase: String,
    done: usize,
    total: usize,
    logs: Vec<String>,
    /// `Ok` = 完成摘要，`Err` = 失败原因
    result: Option<Result<String, String>>,
    /// 转换成功后可以一键打开的书
    finished: Option<PathBuf>,
    /// 用户点了「打开转换结果」，交给 App 在主循环里打开
    open_request: Option<PathBuf>,

    form: SettingsForm,
}

impl Default for ConvertUi {
    fn default() -> Self {
        Self {
            show: false,
            show_settings: false,
            src: String::new(),
            out: String::new(),
            job: None,
            phase: String::new(),
            done: 0,
            total: 0,
            logs: Vec::new(),
            result: None,
            finished: None,
            open_request: None,
            form: SettingsForm {
                temp: String::new(),
                out_dir: String::new(),
                pdg_tool: String::new(),
                pdg_args: String::new(),
                djvu_tool: String::new(),
                djvu_args: String::new(),
            },
        }
    }
}

impl ConvertUi {
    // ------------------------------------------------------------ 打开

    pub fn open(&mut self, src: PathBuf, cfg: &ConvertConfig) {
        self.src = src.to_string_lossy().to_string();
        self.out = default_output(&src, cfg).to_string_lossy().to_string();
        self.job = None;
        self.phase.clear();
        self.done = 0;
        self.total = 0;
        self.logs.clear();
        self.result = None;
        self.finished = None;
        self.open_request = None;
        self.show = true;
    }

    pub fn open_settings(&mut self, cfg: &ConvertConfig) {
        self.form.temp = path_text(&cfg.temp_dir);
        self.form.out_dir = path_text(&cfg.output_dir);
        self.form.pdg_tool = path_text(&cfg.pdg_tool);
        self.form.pdg_args = cfg.pdg_args.clone();
        self.form.djvu_tool = path_text(&cfg.djvu_tool);
        self.form.djvu_args = cfg.djvu_args.clone();
        self.show_settings = true;
    }

    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    pub fn take_open(&mut self) -> Option<PathBuf> {
        self.open_request.take()
    }

    // ------------------------------------------------------------ 消息

    pub fn poll(&mut self) {
        // 先把这一帧积压的消息收完再处理：否则 `job` 的不可变借用
        // 会和 push_log 的可变借用冲突
        let mut msgs: Vec<ConvMsg> = Vec::new();
        if let Some(job) = &self.job {
            while let Ok(m) = job.rx.try_recv() {
                msgs.push(m);
            }
        }
        let mut ended = false;
        for msg in msgs {
            match msg {
                ConvMsg::Phase(s) => {
                    self.phase = s.clone();
                    self.push_log(s);
                }
                ConvMsg::Tick { done, total } => {
                    self.done = done;
                    self.total = total;
                }
                ConvMsg::Log(s) => self.push_log(s),
                ConvMsg::Done(sum) => {
                    self.result = Some(Ok(summarize(&sum)));
                    self.done = sum.pages;
                    self.total = sum.pages;
                    self.finished = Some(sum.output);
                    self.phase = String::from("完成");
                    ended = true;
                }
                ConvMsg::Failed(e) => {
                    self.result = Some(Err(e));
                    self.phase = String::from("失败");
                    ended = true;
                }
            }
        }
        if ended {
            self.job = None;
        }
    }

    fn push_log(&mut self, s: String) {
        if self.logs.last() == Some(&s) {
            return; // 相邻重复行（每页都一样的提示）只留一条
        }
        self.logs.push(s);
        if self.logs.len() > 300 {
            self.logs.drain(..self.logs.len() - 300);
        }
    }

    // ------------------------------------------------------------ 转换窗口

    pub fn window(&mut self, ctx: &egui::Context, cfg: &ConvertConfig) {
        if !self.show {
            return;
        }
        let mut open = self.show;
        let running = self.job.is_some();
        egui::Window::new("格式转换")
            .open(&mut open)
            .resizable(true)
            .default_size([560.0, 460.0])
            .show(ctx, |ui| {
                // 源文件
                ui.horizontal(|ui| {
                    ui.label("源文件");
                    ui.add_enabled(
                        !running,
                        egui::TextEdit::singleline(&mut self.src).desired_width(f32::INFINITY),
                    );
                    // `then + flatten` 把「按钮点击 → 弹对话框」压成一个 Option，
                    // 避免嵌套 if（clippy 的 collapsible_if 在 MSRV 1.85 下无法用 let-chain 修）
                    let picked = ui
                        .add_enabled(!running, egui::Button::new("浏览…"))
                        .clicked()
                        .then(|| {
                            rfd::FileDialog::new()
                                .add_filter("可转换的格式", &["pdf", "epub", "mobi", "pdg", "djvu", "djv"])
                                .pick_file()
                        })
                        .flatten();
                    if let Some(p) = picked {
                        self.src = p.to_string_lossy().to_string();
                        self.out = default_output(&p, cfg).to_string_lossy().to_string();
                        self.reset_progress();
                    }
                });

                // 输出文件
                ui.horizontal(|ui| {
                    ui.label("输出为");
                    ui.add_enabled(
                        !running,
                        egui::TextEdit::singleline(&mut self.out).desired_width(f32::INFINITY),
                    );
                    if ui.add_enabled(!running, egui::Button::new("另存…")).clicked() {
                        let stem = Path::new(&self.src)
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "output".to_string());
                        if let Some(p) = rfd::FileDialog::new()
                            .set_file_name(format!("{stem}.cbz"))
                            .add_filter("CBZ 漫画", &["cbz"])
                            .save_file()
                        {
                            let mut p = p;
                            if p.extension().is_none() {
                                p.set_extension("cbz");
                            }
                            self.out = p.to_string_lossy().to_string();
                            self.reset_progress();
                        }
                    }
                });

                ui.separator();

                // 进度
                if self.total > 0 {
                    let frac = self.done as f32 / self.total.max(1) as f32;
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .text(format!("{} / {}", self.done, self.total))
                            .animate(running),
                    );
                }
                if !self.phase.is_empty() {
                    ui.label(&self.phase);
                }

                // 结果
                if let Some(res) = &self.result {
                    ui.separator();
                    match res {
                        Ok(s) => {
                            ui.colored_label(egui::Color32::from_rgb(40, 150, 80), s);
                            if ui.button("打开转换结果").clicked() {
                                self.open_request = self.finished.clone();
                            }
                        }
                        Err(e) => {
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        }
                    }
                }

                // 日志
                if !self.logs.is_empty() {
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(160.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &self.logs {
                                ui.label(egui::RichText::new(line).weak().small());
                            }
                        });
                }

                ui.separator();
                ui.horizontal(|ui| {
                    let can_start = !running
                        && !self.src.trim().is_empty()
                        && !self.out.trim().is_empty();
                    if ui.add_enabled(can_start, egui::Button::new("开始转换")).clicked() {
                        self.start(cfg.clone());
                    }
                    if ui.add_enabled(running, egui::Button::new("取消")).clicked() {
                        if let Some(j) = &self.job {
                            j.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        self.push_log(String::from("正在取消…"));
                    }
                    if ui.button("转换设置").clicked() {
                        self.show_settings = true;
                    }
                });
            });
        self.show = open;
    }

    fn reset_progress(&mut self) {
        self.job = None;
        self.phase.clear();
        self.done = 0;
        self.total = 0;
        self.logs.clear();
        self.result = None;
        self.finished = None;
        self.open_request = None;
    }

    fn start(&mut self, cfg: ConvertConfig) {
        let src = PathBuf::from(self.src.trim());
        let out = PathBuf::from(self.out.trim());
        self.reset_progress();
        if src.as_os_str().is_empty() || out.as_os_str().is_empty() {
            self.result = Some(Err(String::from("请先选择源文件与输出路径")));
            return;
        }
        match SourceFormat::of(&src) {
            Ok(_) => {}
            Err(e) => {
                self.result = Some(Err(format!("{e:#}")));
                return;
            }
        }
        let (rx, cancel) = spawn_convert(src, out, cfg);
        self.job = Some(Job { rx, cancel });
        self.phase = String::from("已启动…");
    }

    // ------------------------------------------------------------ 设置窗口

    /// 返回 true 表示配置被改动（调用方据此触发持久化）
    pub fn settings_window(&mut self, ctx: &egui::Context, cfg: &mut ConvertConfig) -> bool {
        if !self.show_settings {
            return false;
        }
        let mut open = self.show_settings;
        let mut changed = false;
        egui::Window::new("转换设置")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("PDF、EPUB 由程序内建解析，无需外部工具；PDG、DjVu 需要外部命令行工具。").weak().small());
                ui.add_space(6.0);

                // 目录
                changed |= dir_row(ui, "临时目录", &mut self.form.temp, "留空则使用系统临时目录");
                changed |= dir_row(
                    ui,
                    "输出目录",
                    &mut self.form.out_dir,
                    "留空则输出到源文件所在目录",
                );

                ui.separator();

                // 图片格式
                ui.horizontal(|ui| {
                    ui.label("图片格式");
                    let mut img = cfg.image;
                    egui::ComboBox::from_id_source("conv-image")
                        .selected_text(img.label())
                        .show_ui(ui, |ui| {
                            for v in [OutImage::Keep, OutImage::Jpeg, OutImage::Png] {
                                ui.selectable_value(&mut img, v, v.label());
                            }
                        });
                    if img != cfg.image {
                        cfg.image = img;
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("JPEG 质量");
                    if cfg.image == OutImage::Png {
                        ui.disable();
                    }
                    let mut q = cfg.jpeg_quality as f32;
                    if ui
                        .add(egui::Slider::new(&mut q, 40.0..=100.0).step_by(1.0))
                        .changed()
                    {
                        cfg.jpeg_quality = q as u8;
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("CBZ 压缩");
                    let mut z = cfg.zip;
                    egui::ComboBox::from_id_source("conv-zip")
                        .selected_text(z.label())
                        .show_ui(ui, |ui| {
                            for v in [ZipLevel::Store, ZipLevel::Deflate] {
                                ui.selectable_value(&mut z, v, v.label());
                            }
                        });
                    if z != cfg.zip {
                        cfg.zip = z;
                        changed = true;
                    }
                });

                ui.separator();

                // 外部工具
                tool_row(
                    ui,
                    "PDG 工具",
                    &mut self.form.pdg_tool,
                    &mut self.form.pdg_args,
                    &["Pdg2Pic", "pdg2pic"],
                    "整本批量转换：工具 参数 源目录 输出目录",
                );
                tool_row(
                    ui,
                    "DjVu 工具",
                    &mut self.form.djvu_tool,
                    &mut self.form.djvu_args,
                    &["ddjvu"],
                    "逐页转换：工具 参数 源文件 单页输出，{page} 会替换成页码",
                );

                ui.separator();
                let mut keep = cfg.keep_temp;
                ui.checkbox(&mut keep, "转换后保留临时目录（调试用）");
                if keep != cfg.keep_temp {
                    cfg.keep_temp = keep;
                    changed = true;
                }

                ui.horizontal(|ui| {
                    if ui.button("恢复默认").clicked() {
                        *cfg = ConvertConfig::default();
                        self.form.temp = path_text(&cfg.temp_dir);
                        self.form.out_dir = path_text(&cfg.output_dir);
                        self.form.pdg_tool = path_text(&cfg.pdg_tool);
                        self.form.pdg_args = cfg.pdg_args.clone();
                        self.form.djvu_tool = path_text(&cfg.djvu_tool);
                        self.form.djvu_args = cfg.djvu_args.clone();
                        changed = true;
                    }
                    ui.label(
                        egui::RichText::new("临时文件会在转换结束（成功/失败/取消）后自动删除")
                            .weak()
                            .small(),
                    );
                });
            });
        self.show_settings = open;

        // 表单写回配置
        let t = opt_str(&self.form.temp);
        if t != cfg.temp_dir {
            cfg.temp_dir = t;
            changed = true;
        }
        let o = opt_str(&self.form.out_dir);
        if o != cfg.output_dir {
            cfg.output_dir = o;
            changed = true;
        }
        let p = opt_str(&self.form.pdg_tool);
        if p != cfg.pdg_tool {
            cfg.pdg_tool = p;
            changed = true;
        }
        if self.form.pdg_args != cfg.pdg_args {
            cfg.pdg_args = self.form.pdg_args.clone();
            changed = true;
        }
        let d = opt_str(&self.form.djvu_tool);
        if d != cfg.djvu_tool {
            cfg.djvu_tool = d;
            changed = true;
        }
        if self.form.djvu_args != cfg.djvu_args {
            cfg.djvu_args = self.form.djvu_args.clone();
            changed = true;
        }
        changed
    }
}

// ---------------------------------------------------------------- 小工具

fn summarize(s: &ConvertSummary) -> String {
    format!(
        "完成：{} 页，{:.1} MB，用时 {:.1} 秒{}",
        s.pages,
        s.bytes as f32 / 1024.0 / 1024.0,
        s.elapsed.as_secs_f32(),
        if s.skipped > 0 {
            format!("（跳过 {} 页）", s.skipped)
        } else {
            String::new()
        }
    )
}

fn path_text(p: &Option<PathBuf>) -> String {
    p.as_ref()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn opt_str(s: &str) -> Option<PathBuf> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(PathBuf::from(t))
    }
}

/// 一行「标签 + 路径输入框 + 浏览文件夹」；返回是否有改动
fn dir_row(ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(label);
        if ui
            .add(egui::TextEdit::singleline(text).desired_width(240.0).hint_text(hint))
            .changed()
        {
            changed = true;
        }
        let picked = ui
            .button("浏览…")
            .clicked()
            .then(|| rfd::FileDialog::new().pick_folder())
            .flatten();
        if let Some(p) = picked {
            *text = p.to_string_lossy().to_string();
            changed = true;
        }
    });
    changed
}

/// 外部工具的一整块：路径、参数、自动探测按钮、用法说明
fn tool_row(
    ui: &mut egui::Ui,
    label: &str,
    tool: &mut String,
    args: &mut String,
    names: &[&str],
    usage: &str,
) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(egui::TextEdit::singleline(tool).desired_width(240.0).hint_text("留空则自动在 PATH 中查找"));
        let picked = ui
            .button("浏览…")
            .clicked()
            .then(|| {
                rfd::FileDialog::new()
                    .add_filter("可执行文件", &["exe", "bat", "cmd"])
                    .pick_file()
            })
            .flatten();
        if let Some(p) = picked {
            *tool = p.to_string_lossy().to_string();
        }
        if let Some(p) = ui.button("自动探测").clicked().then(|| find_tool(names)).flatten() {
            *tool = p.to_string_lossy().to_string();
        }
    });
    ui.horizontal(|ui| {
        ui.label("参数");
        ui.add(egui::TextEdit::singleline(args).desired_width(f32::INFINITY));
    });
    ui.label(egui::RichText::new(usage).weak().small().color(ui.visuals().hyperlink_color));
    ui.add_space(4.0);
}
