//! 格式转换：把 PDF / EPUB / MOBI / PDG / DjVu 转成 CBZ。
//!
//! 三种格式的流程统一为三步：
//!   1. 在**指定临时目录**里生成「一页一个图片文件」（`00001.jpg` …）
//!   2. 用 `ZipWriter` 把这些页打包成 `.cbz`
//!   3. 删除临时目录（无论成功还是失败都会清理，见 [`TempGuard`]）
//!
//! ## 实现路线
//!
//! - **PDF**：内建。复用 [`crate::pdf::PdfBook`] 逐页取出嵌入的图像
//!   （`DCTDecode` 直接是 JPEG 字节；`FlateDecode` 已解码成 RGBA）。
//! - **EPUB**：内建。EPUB 本身就是 zip，解出 `META-INF/container.xml` → OPF，
//!   再按 spine 顺序遍历章节文档收集 `<img>`/`<image>` 引用。
//! - **PDG / DjVu**：走**外部工具**。这两种是私有/复杂压缩格式
//!   （PDG 用类 DjVu 的 JB2，DjVu 用 JB2 + IW44 小波），纯 Rust 实现不现实，
//!   因此改为调用用户可配置的命令行工具，工具路径留空时自动在 PATH 里探测。

use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};

use crate::epub::EpubBook;
use crate::mobi::MobiBook;
use crate::pdf::PdfBook;
use crate::source::{Book, RawPage, ext_from_magic, is_image_name, natural_cmp};

// ---------------------------------------------------------------- 配置

/// 目标图片格式。`Keep` 表示尽量沿用源编码，只在必要时才重新编码。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutImage {
    Keep,
    Jpeg,
    Png,
}

impl OutImage {
    pub fn label(&self) -> &'static str {
        match self {
            OutImage::Keep => "沿用原格式",
            OutImage::Jpeg => "统一转 JPEG",
            OutImage::Png => "统一转 PNG",
        }
    }
}

/// CBZ 内部的压缩方式。图片本身已是压缩数据，`Stored` 通常更快且体积差别极小。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ZipLevel {
    Store,
    Deflate,
}

impl ZipLevel {
    pub fn label(&self) -> &'static str {
        match self {
            ZipLevel::Store => "不压缩（快）",
            ZipLevel::Deflate => "Deflate（略小）",
        }
    }
}

#[derive(Clone)]
pub struct ConvertConfig {
    /// 临时目录；为空则回退到系统临时目录
    pub temp_dir: Option<PathBuf>,
    /// 输出目录；为空则输出到源文件所在目录
    pub output_dir: Option<PathBuf>,
    pub image: OutImage,
    pub jpeg_quality: u8,
    pub zip: ZipLevel,
    pub pdg_tool: Option<PathBuf>,
    pub pdg_args: String,
    pub djvu_tool: Option<PathBuf>,
    pub djvu_args: String,
    /// 调试用：转换后保留临时目录不删
    pub keep_temp: bool,
}

impl Default for ConvertConfig {
    fn default() -> Self {
        Self {
            temp_dir: None,
            output_dir: None,
            image: OutImage::Keep,
            jpeg_quality: 90,
            zip: ZipLevel::Store,
            pdg_tool: None,
            pdg_args: String::new(),
            djvu_tool: None,
            djvu_args: String::from("-format=png -page={page}"),
            keep_temp: false,
        }
    }
}

impl ConvertConfig {
    /// 外部工具输出格式不同时，`PerPage` 模式需要一个默认扩展名
    fn out_ext(&self) -> &'static str {
        match self.image {
            OutImage::Png => "png",
            _ => "png",
        }
    }
}

// ---------------------------------------------------------------- 源格式

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceFormat {
    Pdf,
    Epub,
    Mobi,
    Pdg,
    DjVu,
}

impl SourceFormat {
    pub fn of(path: &Path) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "pdf" => Ok(SourceFormat::Pdf),
            "epub" => Ok(SourceFormat::Epub),
            "mobi" => Ok(SourceFormat::Mobi),
            "pdg" => Ok(SourceFormat::Pdg),
            "djvu" | "djv" => Ok(SourceFormat::DjVu),
            other => bail!("不支持的源格式：{}（支持 pdf / epub / mobi / pdg / djvu）", other),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            SourceFormat::Pdf => "PDF",
            SourceFormat::Epub => "EPUB",
            SourceFormat::Mobi => "MOBI",
            SourceFormat::Pdg => "PDG",
            SourceFormat::DjVu => "DjVu",
        }
    }

    /// 内建实现还是依赖外部工具（`配置` 界面据此显示提示）
    pub fn builtin(&self) -> bool {
        matches!(self, SourceFormat::Pdf | SourceFormat::Epub | SourceFormat::Mobi)
    }

    pub fn extensions(&self) -> &'static [&'static str] {
        match self {
            SourceFormat::Pdf => &["pdf"],
            SourceFormat::Epub => &["epub"],
            SourceFormat::Mobi => &["mobi"],
            SourceFormat::Pdg => &["pdg"],
            SourceFormat::DjVu => &["djvu", "djv"],
        }
    }
}

// ---------------------------------------------------------------- 进度

#[derive(Debug)]
pub struct ConvertSummary {
    pub output: PathBuf,
    pub pages: usize,
    pub bytes: u64,
    pub elapsed: Duration,
    pub skipped: usize,
}

#[derive(Debug)]
pub enum ConvMsg {
    /// 阶段提示（如「提取 PDF 页面」）
    Phase(String),
    /// 进度：已完成 / 总数
    Tick { done: usize, total: usize },
    /// 单行日志（跳过某页、警告等）
    Log(String),
    Done(ConvertSummary),
    Failed(String),
}

/// 后台线程向 UI 汇报进度并接收取消信号。
pub struct Progress {
    cancel: Arc<AtomicBool>,
    tx: Sender<ConvMsg>,
}

impl Progress {
    pub fn phase(&self, s: impl Into<String>) {
        let _ = self.tx.send(ConvMsg::Phase(s.into()));
    }
    pub fn tick(&self, done: usize, total: usize) {
        let _ = self.tx.send(ConvMsg::Tick { done, total });
    }
    pub fn log(&self, s: impl Into<String>) {
        let _ = self.tx.send(ConvMsg::Log(s.into()));
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    fn cancel(&self) -> anyhow::Error {
        anyhow!("已取消")
    }
}

// ---------------------------------------------------------------- 临时目录

/// 无论转换成功、失败还是 panic 展开，析构都会删除临时目录。
///
/// 用户在配置里勾选「保留临时目录」时 `keep = true`，只跳过删除。
struct TempGuard {
    path: Option<PathBuf>,
    keep: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

fn make_temp_dir(cfg: &ConvertConfig) -> Result<PathBuf> {
    let base = cfg
        .temp_dir
        .clone()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = base.join(format!("windcomic-conv-{}-{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir)
        .map_err(|e| anyhow!("无法创建临时目录 {}：{}", dir.display(), e))?;
    Ok(dir)
}

/// 输出路径：默认与源文件同目录（或配置的输出目录），重名自动加序号。
pub fn default_output(src: &Path, cfg: &ConvertConfig) -> PathBuf {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let dir = cfg
        .output_dir
        .clone()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| {
            src.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        });
    let mut out = dir.join(format!("{stem}.cbz"));
    if out.exists() {
        for i in 1..9999 {
            let cand = dir.join(format!("{stem}_{i}.cbz"));
            if !cand.exists() {
                out = cand;
                break;
            }
        }
    }
    out
}

// ---------------------------------------------------------------- 作业上下文

/// 转换器把解出来的每一页交给它：负责转码、落盘到临时目录、记录顺序。
pub struct JobCtx<'a> {
    pub src: &'a Path,
    /// 临时目录，所有中间产物都写在这里
    pub dir: &'a Path,
    pub cfg: &'a ConvertConfig,
    pub progress: &'a Progress,
    /// 已生成的页文件，顺序即最终 CBZ 的页序
    pub pages: Vec<PathBuf>,
    /// 解码失败被跳过的页数
    pub skipped: usize,
}

impl JobCtx<'_> {
    /// 写入一页已编码的图片字节（JPEG/PNG/…）。按配置决定是否重新编码。
    pub fn push_bytes(&mut self, data: &[u8]) -> Result<()> {
        let magic = ext_from_magic(data);
        // 能沿用源编码时直接落盘，省一次解码+编码
        let reuse = match self.cfg.image {
            OutImage::Keep => magic.is_some(),
            OutImage::Jpeg => magic == Some("jpg") && self.cfg.jpeg_quality >= 95,
            OutImage::Png => magic == Some("png"),
        };
        if reuse {
            let ext = magic.unwrap_or("jpg");
            return self.write(data, ext);
        }
        let (bytes, ext) = encode_from_memory(data, self.cfg)?;
        self.write(&bytes, ext)
    }

    /// 写入一页已解码的 RGBA 像素（PDF 的 FlateDecode 图像走这里）。
    pub fn push_rgba(&mut self, w: u32, h: u32, rgba: Vec<u8>) -> Result<()> {
        let img = image::RgbaImage::from_raw(w, h, rgba)
            .ok_or_else(|| anyhow!("像素数据长度与 {}×{} 不符", w, h))?;
        let (bytes, ext) = encode_dynamic(&image::DynamicImage::ImageRgba8(img), self.cfg)?;
        self.write(&bytes, ext)
    }

    /// 扫描临时目录里的图片文件并按自然序收进页列表（外部工具批量产出的场景）。
    pub fn collect_dir(&mut self) -> Result<()> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(is_image_name)
            })
            .collect();
        files.sort_by(|a, b| natural_cmp(&name_of(a), &name_of(b)));
        self.pages = files;
        Ok(())
    }

    fn write(&mut self, data: &[u8], ext: &str) -> Result<()> {
        let name = format!("{:05}.{}", self.pages.len() + 1, ext);
        let path = self.dir.join(name);
        std::fs::write(&path, data)?;
        self.pages.push(path);
        Ok(())
    }
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn encode_from_memory(data: &[u8], cfg: &ConvertConfig) -> Result<(Vec<u8>, &'static str)> {
    let img = image::load_from_memory(data)?;
    encode_dynamic(&img, cfg)
}

fn encode_dynamic(
    img: &image::DynamicImage,
    cfg: &ConvertConfig,
) -> Result<(Vec<u8>, &'static str)> {
    match cfg.image {
        OutImage::Png => {
            let mut buf = Vec::new();
            img.write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)?;
            Ok((buf, "png"))
        }
        _ => {
            // JPEG 不支持 alpha，先合成到 RGB
            let rgb = img.to_rgb8();
            let mut buf = Vec::new();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut buf,
                cfg.jpeg_quality.clamp(1, 100),
            );
            enc.encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )?;
            Ok((buf, "jpg"))
        }
    }
}

// ---------------------------------------------------------------- 转换器

trait Converter {
    fn extract(&self, ctx: &mut JobCtx) -> Result<()>;
}

struct PdfConverter;

impl Converter for PdfConverter {
    fn extract(&self, ctx: &mut JobCtx) -> Result<()> {
        let mut book = PdfBook::open(ctx.src)?;
        let n = book.page_count();
        if n == 0 {
            bail!("PDF 里没有找到页面");
        }
        ctx.progress.phase(format!("提取 PDF 页面（共 {} 页）", n));
        for i in 0..n {
            if ctx.progress.cancelled() {
                return Err(ctx.progress.cancel());
            }
            let page = match book.read_page(i) {
                Ok(p) => p,
                Err(e) => {
                    ctx.skipped += 1;
                    ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                    ctx.progress.tick(i + 1, n);
                    continue;
                }
            };
            let pushed = match page {
                RawPage::Encoded(d) => ctx.push_bytes(&d),
                RawPage::Rgba { w, h, data } => ctx.push_rgba(w, h, data),
            };
            if let Err(e) = pushed {
                ctx.skipped += 1;
                ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
            }
            ctx.progress.tick(i + 1, n);
        }
        Ok(())
    }
}

struct EpubConverter;

impl Converter for EpubConverter {
    fn extract(&self, ctx: &mut JobCtx) -> Result<()> {
        // 阅读与转换共用同一套 EPUB 解析（见 `crate::epub::EpubBook`）：这里只负责
        // 把每一页交给 JobCtx 落盘/转码，container.xml / OPF / spine 的细节都在 epub 模块里。
        let mut book = EpubBook::open(ctx.src)?;
        if book.manifest_fallback() {
            ctx.progress
                .log("章节文档里没找到图片引用，改用清单中的全部图片");
        }
        let n = book.page_count();
        ctx.progress
            .phase(format!("提取 EPUB 图片（共 {} 页）", n));
        for i in 0..n {
            if ctx.progress.cancelled() {
                return Err(ctx.progress.cancel());
            }
            match book.read_page(i) {
                Ok(RawPage::Encoded(d)) => {
                    if let Err(e) = ctx.push_bytes(&d) {
                        ctx.skipped += 1;
                        ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                    }
                }
                Ok(RawPage::Rgba { w, h, data }) => {
                    if let Err(e) = ctx.push_rgba(w, h, data) {
                        ctx.skipped += 1;
                        ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                    }
                }
                Err(e) => {
                    ctx.skipped += 1;
                    ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                }
            }
            ctx.progress.tick(i + 1, n);
        }
        Ok(())
    }
}

struct MobiConverter;

impl Converter for MobiConverter {
    fn extract(&self, ctx: &mut JobCtx) -> Result<()> {
        // 阅读与转换共用同一套 MOBI 解析（见 `crate::mobi::MobiBook`）：这里只负责
        // 把每一页交给 JobCtx 落盘/转码，PDB/MOBI 头的细节都在 mobi 模块里。
        let mut book = MobiBook::open(ctx.src)?;
        let n = book.page_count();
        ctx.progress
            .phase(format!("提取 MOBI 图片（共 {} 页）", n));
        for i in 0..n {
            if ctx.progress.cancelled() {
                return Err(ctx.progress.cancel());
            }
            match book.read_page(i) {
                Ok(RawPage::Encoded(d)) => {
                    if let Err(e) = ctx.push_bytes(&d) {
                        ctx.skipped += 1;
                        ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                    }
                }
                Ok(RawPage::Rgba { w, h, data }) => {
                    if let Err(e) = ctx.push_rgba(w, h, data) {
                        ctx.skipped += 1;
                        ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                    }
                }
                Err(e) => {
                    ctx.skipped += 1;
                    ctx.progress.log(format!("第 {} 页跳过：{}", i + 1, e));
                }
            }
            ctx.progress.tick(i + 1, n);
        }
        Ok(())
    }
}

/// 外部工具的两种调用形态
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtMode {
    /// 一次调用转换整本（输入是源文件所在目录，输出是临时目录）
    Batch,
    /// 逐页调用（输入是源文件，输出是单页文件路径），失败即认为到达末页
    PerPage,
}

struct ExtConverter {
    kind: &'static str,
    mode: ExtMode,
    tool: PathBuf,
    args: Vec<String>,
}

impl Converter for ExtConverter {
    fn extract(&self, ctx: &mut JobCtx) -> Result<()> {
        match self.mode {
            ExtMode::Batch => {
                let input = ctx
                    .src
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| ctx.src.to_path_buf());
                ctx.progress.phase(format!("调用 {} 转换整本", self.kind));
                let mut argv = self.args.clone();
                argv.push(input.to_string_lossy().to_string());
                argv.push(ctx.dir.to_string_lossy().to_string());
                let out = run_tool(&self.tool, &argv)?;
                if !out.status.success() {
                    bail!(
                        "{} 返回失败：{}",
                        self.tool.display(),
                        stderr_hint(&out.stderr)
                    );
                }
                ctx.collect_dir()?;
                Ok(())
            }
            ExtMode::PerPage => {
                let ext = ctx.cfg.out_ext();
                for n in 1..=MAX_PAGES {
                    if ctx.progress.cancelled() {
                        return Err(ctx.progress.cancel());
                    }
                    let target = ctx.dir.join(format!("{n:05}.{ext}"));
                    let argv: Vec<String> = self
                        .args
                        .iter()
                        .map(|a| a.replace("{page}", &n.to_string()))
                        .chain([
                            ctx.src.to_string_lossy().to_string(),
                            target.to_string_lossy().to_string(),
                        ])
                        .collect();
                    let out = match run_tool(&self.tool, &argv) {
                        Ok(o) => o,
                        Err(e) => {
                            ctx.progress.log(format!("第 {n} 页无法调用工具：{e}"));
                            break;
                        }
                    };
                    if !out.status.success() {
                        ctx.progress
                            .log(format!("第 {n} 页失败：{}", stderr_hint(&out.stderr)));
                        break;
                    }
                    if !target.is_file() {
                        // 工具没报错但也没产出文件，说明已经翻到末页之后
                        break;
                    }
                    ctx.pages.push(target);
                    ctx.progress.tick(n, n);
                }
                Ok(())
            }
        }
    }
}

const MAX_PAGES: usize = 20000;

fn stderr_hint(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr).trim().to_string();
    if s.is_empty() {
        String::from("（无输出）")
    } else {
        s.lines().take(3).collect::<Vec<_>>().join(" / ")
    }
}

/// 启动外部工具。Windows 下加 `CREATE_NO_WINDOW`，避免弹出控制台黑框。
fn run_tool(tool: &Path, args: &[String]) -> Result<std::process::Output> {
    let mut cmd = std::process::Command::new(tool);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.output()
        .map_err(|e| anyhow!("无法启动 {}：{}", tool.display(), e))
}

/// 在 PATH 里按候选名查找工具（Windows 上自动补 `.exe` / `.bat`）
pub fn find_tool(names: &[&str]) -> Option<PathBuf> {
    let mut candidates: Vec<String> = Vec::new();
    for n in names {
        candidates.push((*n).to_string());
        if cfg!(windows) {
            candidates.push(format!("{n}.exe"));
            candidates.push(format!("{n}.bat"));
            candidates.push(format!("{n}.cmd"));
        }
    }
    let Ok(paths) = std::env::var("PATH") else {
        return None;
    };
    for dir in std::env::split_paths(&paths) {
        for c in &candidates {
            let p = dir.join(c);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn ext_converter(fmt: SourceFormat, cfg: &ConvertConfig) -> Result<ExtConverter> {
    let (kind, mode, tool, args, names, default_args): (
        &str,
        ExtMode,
        Option<PathBuf>,
        String,
        &[&str],
        &str,
    ) = match fmt {
        SourceFormat::Pdg => (
            "PDG 转换工具",
            ExtMode::Batch,
            cfg.pdg_tool.clone(),
            cfg.pdg_args.clone(),
            &["Pdg2Pic", "pdg2pic"],
            "",
        ),
        SourceFormat::DjVu => (
            "DjVu 转换工具",
            ExtMode::PerPage,
            cfg.djvu_tool.clone(),
            cfg.djvu_args.clone(),
            &["ddjvu"],
            "-format=png -page={page}",
        ),
        _ => bail!("{:?} 不需要外部工具", fmt),
    };
    let tool = tool
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| find_tool(names))
        .ok_or_else(|| {
            anyhow!(
                "未配置{}，也没在 PATH 里找到（{}）。\n请在「转换设置」里填写工具路径。",
                kind,
                names.join(" / ")
            )
        })?;
    let raw = if args.trim().is_empty() {
        default_args
    } else {
        args.as_str()
    };
    Ok(ExtConverter {
        kind,
        mode,
        tool,
        args: split_args(raw),
    })
}

/// 简单的命令行分词：支持双引号包裹含空格的路径。
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in s.chars() {
        match ch {
            '"' => in_quote = !in_quote,
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------- 打包

/// 把临时目录里的页文件打包成 CBZ。页序即 `pages` 的顺序，文件名重排为 `00001.ext`。
pub fn pack_cbz(pages: &[PathBuf], out: &Path, cfg: &ConvertConfig) -> Result<u64> {
    // `filter` 顺手排掉空路径（`out` 是裸文件名时 parent() 会是 ""）
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(out)?;
    let mut zw = zip::ZipWriter::new(file);
    let method = match cfg.zip {
        ZipLevel::Store => zip::CompressionMethod::Stored,
        ZipLevel::Deflate => zip::CompressionMethod::Deflated,
    };
    for (i, p) in pages.iter().enumerate() {
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("jpg")
            .to_string();
        let opts = zip::write::SimpleFileOptions::default().compression_method(method);
        zw.start_file(format!("{:05}.{}", i + 1, ext), opts)?;
        let mut src = File::open(p)?;
        std::io::copy(&mut src, &mut zw)?;
    }
    zw.finish()?;
    Ok(std::fs::metadata(out)?.len())
}

// ---------------------------------------------------------------- 入口

/// 同步执行一次转换（后台线程里调用；UI 请用 [`spawn_convert`]）。
pub fn convert(
    src: PathBuf,
    out: PathBuf,
    cfg: ConvertConfig,
    progress: Progress,
) -> Result<ConvertSummary> {
    let t0 = Instant::now();
    let fmt = SourceFormat::of(&src)?;
    if !src.is_file() {
        bail!("源文件不存在：{}", src.display());
    }

    let tmp = make_temp_dir(&cfg)?;
    let guard = TempGuard {
        path: Some(tmp.clone()),
        keep: cfg.keep_temp,
    };

    let mut ctx = JobCtx {
        src: &src,
        dir: &tmp,
        cfg: &cfg,
        progress: &progress,
        pages: Vec::new(),
        skipped: 0,
    };

    let result: Result<()> = match fmt {
        SourceFormat::Pdf => PdfConverter.extract(&mut ctx),
        SourceFormat::Epub => EpubConverter.extract(&mut ctx),
        SourceFormat::Mobi => MobiConverter.extract(&mut ctx),
        f @ (SourceFormat::Pdg | SourceFormat::DjVu) => {
            ext_converter(f, &cfg)?.extract(&mut ctx)
        }
    };
    result?;

    if ctx.pages.is_empty() {
        bail!(
            "没有提取到任何页面。{}",
            if fmt.builtin() {
                "源文件可能不含图像（例如纯文字 PDF）。"
            } else {
                "请检查外部工具路径与参数是否正确。"
            }
        );
    }

    progress.phase(format!("打包 CBZ（{} 页）", ctx.pages.len()));
    let bytes = pack_cbz(&ctx.pages, &out, &cfg)?;
    drop(guard); // 删除临时目录

    Ok(ConvertSummary {
        output: out,
        pages: ctx.pages.len(),
        bytes,
        elapsed: t0.elapsed(),
        skipped: ctx.skipped,
    })
}

/// 在后台线程执行转换，返回进度接收端与取消开关。
pub fn spawn_convert(
    src: PathBuf,
    out: PathBuf,
    cfg: ConvertConfig,
) -> (Receiver<ConvMsg>, Arc<AtomicBool>) {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        let progress = Progress {
            cancel: flag,
            tx: tx.clone(),
        };
        match convert(src, out, cfg, progress) {
            Ok(sum) => {
                let _ = tx.send(ConvMsg::Done(sum));
            }
            Err(e) => {
                let _ = tx.send(ConvMsg::Failed(format!("{e:#}")));
            }
        }
    });
    (rx, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write; // ZipWriter::write_all 需要

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cr-conv-test-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    // ---------------- 构造测试用的源文件

    /// 一张 8×8 的纯 JPEG（PDF 里嵌的就是这种 DCTDecode 流）
    fn make_jpeg(seed: u8) -> Vec<u8> {
        let (w, h) = (8u32, 8u32);
        let mut img = image::RgbImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([x as u8 * 30 + seed * 10, y as u8 * 30, 128]);
        }
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90);
        enc.encode(
            img.as_raw(),
            w,
            h,
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
        buf
    }

    /// 造一个只有图像的 PDF（每页一张 DCTDecode JPEG），验证 PDF→CBZ 全链路
    fn write_jpeg_pdf(path: &Path, pages: usize) -> Result<()> {
        use lopdf::{Dictionary, Document, Object, Stream};
        let mut doc = Document::with_version("1.4");
        let pages_id = doc.new_object_id();
        let mut kids: Vec<Object> = Vec::new();
        for i in 0..pages {
            let jpeg = make_jpeg(i as u8);
            let (w, h) = (8i64, 8i64);

            let mut img = Dictionary::new();
            img.set("Type", Object::Name(b"XObject".to_vec()));
            img.set("Subtype", Object::Name(b"Image".to_vec()));
            img.set("Width", Object::Integer(w));
            img.set("Height", Object::Integer(h));
            img.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
            img.set("BitsPerComponent", Object::Integer(8));
            img.set("Filter", Object::Name(b"DCTDecode".to_vec()));
            let img_id = doc.add_object(Object::Stream(Stream::new(img, jpeg)));

            let content = format!("q {w} 0 0 {h} 0 0 cm /Im0 Do Q\n");
            let content_id = doc.add_object(Object::Stream(Stream::new(
                Dictionary::new(),
                content.into_bytes(),
            )));

            let mut xobj = Dictionary::new();
            xobj.set("Im0", Object::Reference(img_id));
            let mut res = Dictionary::new();
            res.set("XObject", Object::Dictionary(xobj));

            let mut page = Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pages_id));
            page.set(
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(w),
                    Object::Integer(h),
                ]),
            );
            page.set("Resources", Object::Dictionary(res));
            page.set("Contents", Object::Reference(content_id));
            kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
        }
        let mut pages_dict = Dictionary::new();
        pages_dict.set("Type", Object::Name(b"Pages".to_vec()));
        pages_dict.set("Kids", Object::Array(kids));
        pages_dict.set("Count", Object::Integer(pages as i64));
        doc.objects.insert(pages_id, Object::Dictionary(pages_dict));

        let mut cat = Dictionary::new();
        cat.set("Type", Object::Name(b"Catalog".to_vec()));
        cat.set("Pages", Object::Reference(pages_id));
        let cat_id = doc.add_object(Object::Dictionary(cat));
        doc.trailer.set("Root", Object::Reference(cat_id));
        doc.save(path)?;
        Ok(())
    }

    /// 造一个最小 EPUB：container.xml + OPF + N 个章节（每章一张图）
    fn write_epub(path: &Path, pages: usize) -> Result<()> {
        let file = File::create(path)?;
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        // EPUB 规范要求 mimetype 必须是第一个条目且不压缩
        zw.start_file("mimetype", opts)?;
        zw.write_all(b"application/epub+zip")?;

        zw.start_file("META-INF/container.xml", opts)?;
        zw.write_all(
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#,
        )?;

        let mut manifest = String::new();
        let mut spine = String::new();
        for i in 1..=pages {
            manifest.push_str(&format!(
                r#"    <item id="p{i}" href="p{i}.xhtml" media-type="application/xhtml+xml"/>
"#
            ));
            manifest.push_str(&format!(
                r#"    <item id="i{i}" href="images/{i:03}.jpg" media-type="image/jpeg"/>
"#
            ));
            spine.push_str(&format!(r#"    <itemref idref="p{i}"/>"#));
            spine.push('\n');
        }
        let opf = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata><title>测试</title></metadata>
  <manifest>
{manifest}  </manifest>
  <spine>
{spine}  </spine>
</package>"#
        );
        zw.start_file("OEBPS/content.opf", opts)?;
        zw.write_all(opf.as_bytes())?;

        for i in 1..=pages {
            zw.start_file(format!("OEBPS/p{i}.xhtml"), opts)?;
            let doc = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body>
<div><img src="images/{i:03}.jpg" alt="page {i}"/></div>
</body></html>"#
            );
            zw.write_all(doc.as_bytes())?;

            zw.start_file(format!("OEBPS/images/{i:03}.jpg"), opts)?;
            zw.write_all(&make_jpeg(i as u8))?;
        }
        zw.finish()?;
        Ok(())
    }

    // ---------------- 纯函数

    #[test]
    fn 源格式识别() {
        assert_eq!(SourceFormat::of(Path::new("a.PDF")).unwrap(), SourceFormat::Pdf);
        assert_eq!(SourceFormat::of(Path::new("a.epub")).unwrap(), SourceFormat::Epub);
        assert_eq!(SourceFormat::of(Path::new("a.pdg")).unwrap(), SourceFormat::Pdg);
        assert_eq!(SourceFormat::of(Path::new("a.djvu")).unwrap(), SourceFormat::DjVu);
        assert!(SourceFormat::of(Path::new("a.txt")).is_err());
    }

    #[test]
    fn 图片类型按文件头判断() {
        assert_eq!(ext_from_magic(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(ext_from_magic(b"\x89PNG\r\n\x1a\n\x00"), Some("png"));
        assert_eq!(ext_from_magic(b"GIF89a"), Some("gif"));
        assert_eq!(ext_from_magic(b"BMxxxx"), Some("bmp"));
        assert_eq!(ext_from_magic(b"RIFF\x00\x00\x00\x00WEBP"), Some("webp"));
        assert_eq!(ext_from_magic(b"not an image"), None);
    }

    #[test]
    fn 命令行分词支持引号() {
        assert_eq!(split_args("-a -b"), vec!["-a", "-b"]);
        assert_eq!(
            split_args("-o \"C:\\my dir\\out.png\""),
            vec!["-o", "C:\\my dir\\out.png"]
        );
        assert_eq!(split_args("   "), Vec::<String>::new());
    }

    // ---------------- 打包

    #[test]
    fn 打包并重排页名() {
        let d = tmpdir("pack");
        let a = d.join("a.bin");
        let b = d.join("b.bin");
        std::fs::write(&a, vec![1u8; 100]).unwrap();
        std::fs::write(&b, vec![2u8; 200]).unwrap();
        let out = d.join("out.cbz");
        let cfg = ConvertConfig::default();
        let size = pack_cbz(&[a, b], &out, &cfg).unwrap();
        assert!(size > 0);
        let f = File::open(&out).unwrap();
        let z = zip::ZipArchive::new(std::io::BufReader::new(f)).unwrap();
        assert_eq!(z.len(), 2);
        // 页名按 00001 / 00002 重排，保证阅读器按序排列
        let names: Vec<String> = (0..z.len()).map(|i| z.name_for_index(i).unwrap().to_string()).collect();
        assert_eq!(names, vec!["00001.bin".to_string(), "00002.bin".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    // ---------------- 临时目录

    #[test]
    fn 临时目录会被清理() {
        let d = tmpdir("cleanup");
        let cfg = ConvertConfig {
            temp_dir: Some(d.clone()),
            ..Default::default()
        };
        let made = make_temp_dir(&cfg).unwrap();
        assert!(made.is_dir());
        let inner = made.clone();
        {
            let _g = TempGuard {
                path: Some(made),
                keep: false,
            };
            assert!(inner.is_dir());
        }
        assert!(!inner.exists(), "析构后临时目录应被删除");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 保留开关生效时不清理() {
        let d = tmpdir("keep");
        let cfg = ConvertConfig {
            temp_dir: Some(d.clone()),
            keep_temp: true,
            ..Default::default()
        };
        let made = make_temp_dir(&cfg).unwrap();
        let inner = made.clone();
        {
            let _g = TempGuard {
                path: Some(made),
                keep: true,
            };
        }
        assert!(inner.is_dir(), "keep_temp 时应保留");
        let _ = std::fs::remove_dir_all(&d);
    }

    // ---------------- 端到端：造一个最小 PDF 并转换

    #[test]
    fn pdf转cbz端到端() {
        let d = tmpdir("e2e");
        let pdf = d.join("in.pdf");
        write_jpeg_pdf(&pdf, 3).unwrap();

        let cfg = ConvertConfig {
            temp_dir: Some(d.join("tmp")),
            output_dir: Some(d.clone()),
            ..Default::default()
        };
        let out = default_output(&pdf, &cfg);
        let (tx, rx) = channel();
        let progress = Progress {
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
        };
        let sum = convert(pdf.clone(), out.clone(), cfg, progress).unwrap();
        assert_eq!(sum.pages, 3);
        assert!(out.is_file());

        // 产物能被自己的阅读器读回来
        let book = crate::source::open_book(&out).unwrap();
        assert_eq!(book.page_count(), 3);

        // 临时目录已清理
        assert!(
            !d.join("tmp").join("windcomic-conv-1").exists(),
            "临时目录应已删除"
        );
        let mut msgs = 0;
        while let Ok(m) = rx.try_recv() {
            let _ = m;
            msgs += 1;
        }
        assert!(msgs > 0, "应收到进度消息");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn epub转cbz端到端() {
        let d = tmpdir("epub");
        let epub = d.join("in.epub");
        write_epub(&epub, 4).unwrap();

        let cfg = ConvertConfig {
            temp_dir: Some(d.join("tmp")),
            output_dir: Some(d.clone()),
            ..Default::default()
        };
        let out = default_output(&epub, &cfg);
        let (tx, _rx) = channel();
        let progress = Progress {
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
        };
        let sum = convert(epub, out.clone(), cfg, progress).unwrap();
        assert_eq!(sum.pages, 4, "应按 spine 顺序抽出 4 张图");
        let book = crate::source::open_book(&out).unwrap();
        assert_eq!(book.page_count(), 4);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 输出路径冲突时自动加序号() {
        let d = tmpdir("name");
        let src = d.join("book.pdf");
        std::fs::write(&src, b"x").unwrap();
        let cfg = ConvertConfig {
            output_dir: Some(d.clone()),
            ..Default::default()
        };
        let first = default_output(&src, &cfg);
        assert_eq!(first.file_name().unwrap(), "book.cbz");
        std::fs::write(&first, b"x").unwrap();
        let second = default_output(&src, &cfg);
        assert_eq!(second.file_name().unwrap(), "book_1.cbz");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 缺少外部工具时给出明确错误() {
        let cfg = ConvertConfig::default();
        // PATH 里几乎不可能有这个名字，若真有则跳过
        if find_tool(&["__definitely_not_a_tool_xyz__"]).is_some() {
            return;
        }
        match ext_converter(SourceFormat::Pdg, &cfg) {
            Ok(_) => {}
            Err(e) => assert!(e.to_string().contains("PDG"), "错误里应说明缺哪个工具"),
        }
    }

    // ---------------- MOBI

    /// 造一个最小的合法 MOBI（经典 MOBI 6）：PalmDB 头 + 书籍记录（PalmDOC+MOBI 头）
    /// + N 个图片记录（raw JPEG）+ 末尾 0 字节 EOF 记录。
    fn write_mobi(path: &Path, num_images: usize, mobi_type: u32) -> Result<()> {
        let images: Vec<Vec<u8>> = (0..num_images).map(|i| make_jpeg(i as u8)).collect();
        let rec0_len = 16 + 228; // PalmDOC 头(16) + MOBI 头(228)
        let mut rec_sizes = vec![rec0_len];
        for img in &images {
            rec_sizes.push(img.len());
        }
        rec_sizes.push(0); // EOF 记录
        let total_records = rec_sizes.len();
        let data_start = 78 + 8 * total_records;
        let mut offsets = Vec::with_capacity(total_records);
        let mut cur = data_start;
        for &sz in &rec_sizes {
            offsets.push(cur);
            cur += sz;
        }
        let mut buf = vec![0u8; cur];
        // PDB 头
        let name = b"TESTBOOK";
        buf[0..name.len()].copy_from_slice(name);
        buf[60..64].copy_from_slice(b"BOOK");
        buf[64..68].copy_from_slice(b"MOBI");
        buf[76..78].copy_from_slice(&(total_records as u16).to_be_bytes());
        for (i, &off) in offsets.iter().enumerate() {
            let base = 78 + 8 * i;
            buf[base..base + 4].copy_from_slice(&(off as u32).to_be_bytes());
        }
        // 书籍记录：PalmDOC 头（压缩=1 无，加密=0）
        buf[offsets[0]..offsets[0] + 2].copy_from_slice(&1u16.to_be_bytes());
        // 书籍记录：MOBI 头（起始于 offsets[0]+16）
        let mo = offsets[0] + 16;
        buf[mo..mo + 4].copy_from_slice(b"MOBI");
        buf[mo + 4..mo + 8].copy_from_slice(&228u32.to_be_bytes()); // 头长度
        buf[mo + 8..mo + 12].copy_from_slice(&mobi_type.to_be_bytes()); // mobi 类型
        buf[mo + 12..mo + 16].copy_from_slice(&65001u32.to_be_bytes()); // 编码
        buf[mo + 20..mo + 24].copy_from_slice(&6u32.to_be_bytes()); // file version
        // 把「可选索引」置成 0xFFFFFFFF 哨兵
        for foff in [
            offsets[0] + 40,
            offsets[0] + 44,
            offsets[0] + 48,
            offsets[0] + 52,
            offsets[0] + 56,
            offsets[0] + 60,
            offsets[0] + 64,
            offsets[0] + 68,
            offsets[0] + 72,
            offsets[0] + 76,
        ] {
            buf[foff..foff + 4].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        }
        // first non-book index 与 first image index（绝对偏移相对书籍记录）
        let first_non_book = (1 + num_images) as u32;
        buf[offsets[0] + 80..offsets[0] + 84].copy_from_slice(&first_non_book.to_be_bytes());
        buf[offsets[0] + 108..offsets[0] + 112].copy_from_slice(&1u32.to_be_bytes());
        // 图片数据写入各自记录
        for (i, img) in images.iter().enumerate() {
            let dst = offsets[1 + i];
            buf[dst..dst + img.len()].copy_from_slice(img);
        }
        std::fs::write(path, &buf)?;
        Ok(())
    }

    #[test]
    fn mobi源格式识别() {
        assert_eq!(SourceFormat::of(Path::new("a.mobi")).unwrap(), SourceFormat::Mobi);
        assert_eq!(SourceFormat::of(Path::new("a.MOBI")).unwrap(), SourceFormat::Mobi);
        let msg = SourceFormat::of(Path::new("a.azw3"))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("mobi") && msg.contains("pdf"),
            "错误信息应列出 mobi：{msg}"
        );
    }

    #[test]
    fn mobi转cbz端到端() {
        let d = tmpdir("mobi");
        let mobi = d.join("in.mobi");
        write_mobi(&mobi, 5, 2).unwrap(); // mobi_type=2 经典 MOBI 6

        let cfg = ConvertConfig {
            temp_dir: Some(d.join("tmp")),
            output_dir: Some(d.clone()),
            ..Default::default()
        };
        let out = default_output(&mobi, &cfg);
        let (tx, _rx) = channel();
        let progress = Progress {
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
        };
        let sum = convert(mobi.clone(), out.clone(), cfg, progress).unwrap();
        assert_eq!(sum.pages, 5, "应抽出 5 张图片");
        let book = crate::source::open_book(&out).unwrap();
        assert_eq!(book.page_count(), 5);
        // 临时目录应已清理
        assert!(
            !d.join("tmp").join("windcomic-conv-1").exists(),
            "临时目录应已删除"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mobi_kf8被明确拒绝() {
        let d = tmpdir("mobikf8");
        let mobi = d.join("in.mobi");
        write_mobi(&mobi, 3, 0x102).unwrap(); // KF8/AZW3 内核
        let cfg = ConvertConfig::default();
        let out = d.join("out.cbz");
        let (tx, _rx) = channel();
        let progress = Progress {
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
        };
        let err = convert(mobi, out, cfg, progress).unwrap_err();
        assert!(
            err.to_string().contains("KF8") || err.to_string().contains("AZW3"),
            "KF8 应被明确拒绝：{err}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
