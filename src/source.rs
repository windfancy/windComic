//! 书籍抽象：统一不同格式（CBZ/ZIP、CB7/7Z、PDF、MOBI、EPUB、图片文件夹、单图、RAR）的访问方式。
//!
//! 设计要点：打开时只建索引（不解码任何图片），翻页时才按页随机读取。

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

pub const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff", "tif", "ico", "qoi", "tga",
];

/// 判断归档内条目名是否是可显示的图片页
pub fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let file = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    if file.is_empty() || file.starts_with('.') {
        return false;
    }
    if lower.contains("__macosx/") || lower.contains("__macosx\\") {
        return false;
    }
    match file.rsplit_once('.') {
        Some((_, ext)) => IMAGE_EXTS.contains(&ext),
        None => false,
    }
}

// ---------------------------------------------------------------- 图片类型探测

/// 用文件头判断图片类型，避免依赖扩展名（转换器/归档产出的名字未必可信）。
pub fn ext_from_magic(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        return Some("jpg");
    }
    if data.len() >= 8 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if data.len() >= 6 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return Some("gif");
    }
    if data.len() >= 2 && data.starts_with(b"BM") {
        return Some("bmp");
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

// ---------------------------------------------------------------- 自然排序
// 让 2.jpg 排在 10.jpg 前面，而不是字典序的 "10.jpg" < "2.jpg"

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Tok {
    Num(u64),
    Str(String),
}

fn natural_tokens(s: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            if !text.is_empty() {
                out.push(Tok::Str(std::mem::take(&mut text)));
            }
            let mut num = String::new();
            num.push(c);
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() {
                    num.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            out.push(Tok::Num(num.parse::<u64>().unwrap_or(u64::MAX)));
        } else {
            text.push(c.to_ascii_lowercase());
        }
    }
    if !text.is_empty() {
        out.push(Tok::Str(text));
    }
    out
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    natural_tokens(a).cmp(&natural_tokens(b))
}

// ---------------------------------------------------------------- 数据抽象

/// 一页的原始数据：要么是标准编码的图片字节，要么是已解码的 RGBA 像素
pub enum RawPage {
    Encoded(Vec<u8>),
    Rgba { w: u32, h: u32, data: Vec<u8> },
}

/// 书籍元信息（主线程持有，不含文件句柄）
#[derive(Clone)]
pub struct BookMeta {
    pub title: String,
    pub path: String,
    pub page_names: Vec<String>,
}

pub trait Book: Send {
    fn meta(&self) -> BookMeta;
    fn page_count(&self) -> usize;
    fn read_page(&mut self, index: usize) -> Result<RawPage>;
}

// ---------------------------------------------------------------- ZIP / CBZ

pub struct ZipBook {
    archive: zip::ZipArchive<BufReader<File>>,
    meta: BookMeta,
    indices: Vec<usize>,
}

impl ZipBook {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let archive = zip::ZipArchive::new(BufReader::new(file))?;
        let mut items: Vec<(String, usize)> = Vec::new();
        for i in 0..archive.len() {
            let name = match archive.name_for_index(i) {
                Some(n) => n.to_string(),
                None => continue,
            };
            if is_image_name(&name) {
                items.push((name, i));
            }
        }
        if items.is_empty() {
            return Err(anyhow!("压缩包里没有找到图片文件"));
        }
        items.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        let page_names: Vec<String> = items.iter().map(|(n, _)| n.clone()).collect();
        let indices = items.iter().map(|(_, i)| *i).collect();
        let meta = BookMeta {
            title: file_stem(path),
            path: path.to_string_lossy().to_string(),
            page_names,
        };
        Ok(Self { archive, meta, indices })
    }
}

impl Book for ZipBook {
    fn meta(&self) -> BookMeta {
        self.meta.clone()
    }
    fn page_count(&self) -> usize {
        self.indices.len()
    }
    fn read_page(&mut self, index: usize) -> Result<RawPage> {
        let i = *self
            .indices
            .get(index)
            .ok_or_else(|| anyhow!("页码越界：{}", index))?;
        let mut entry = self.archive.by_index(i)?;
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        if buf.is_empty() {
            return Err(anyhow!("该页内容为空"));
        }
        Ok(RawPage::Encoded(buf))
    }
}

// ---------------------------------------------------------------- 7Z / CB7

pub struct SevenZBook {
    path: PathBuf,
    meta: BookMeta,
}

impl SevenZBook {
    pub fn open(path: &Path) -> Result<Self> {
        let mut names: Vec<String> = Vec::new();
        {
            let mut reader = sevenz_rust::SevenZReader::open(path, sevenz_rust::Password::empty())?;
            reader.for_each_entries(|entry, _| {
                let name = entry.name().to_string();
                if is_image_name(&name) {
                    names.push(name);
                }
                Ok(true)
            })?;
        }
        if names.is_empty() {
            return Err(anyhow!("压缩包里没有找到图片文件"));
        }
        names.sort_by(|a, b| natural_cmp(a, b));
        let meta = BookMeta {
            title: file_stem(path),
            path: path.to_string_lossy().to_string(),
            page_names: names,
        };
        Ok(Self {
            path: path.to_path_buf(),
            meta,
        })
    }
}

impl Book for SevenZBook {
    fn meta(&self) -> BookMeta {
        self.meta.clone()
    }
    fn page_count(&self) -> usize {
        self.meta.page_names.len()
    }
    fn read_page(&mut self, index: usize) -> Result<RawPage> {
        let target = self
            .meta
            .page_names
            .get(index)
            .ok_or_else(|| anyhow!("页码越界：{}", index))?
            .clone();
        let mut found: Option<Vec<u8>> = None;
        let mut reader =
            sevenz_rust::SevenZReader::open(&self.path, sevenz_rust::Password::empty())?;
        reader.for_each_entries(|entry, r| {
            if entry.name() == target {
                let mut buf = Vec::new();
                r.read_to_end(&mut buf)?;
                found = Some(buf);
                return Ok(false);
            }
            Ok(true)
        })?;
        match found {
            Some(b) if !b.is_empty() => Ok(RawPage::Encoded(b)),
            Some(_) => Err(anyhow!("该页内容为空")),
            None => Err(anyhow!("未找到页：{}", target)),
        }
    }
}

// ---------------------------------------------------------------- 图片文件夹 / 单图

pub struct DirBook {
    meta: BookMeta,
    files: Vec<PathBuf>,
}

impl DirBook {
    pub fn open(path: &Path) -> Result<Self> {
        let mut files: Vec<PathBuf> = Vec::new();
        if path.is_dir() {
            for entry in walkdir::WalkDir::new(path)
                .follow_links(true)
                .min_depth(1)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if entry.file_type().is_file()
                    && is_image_name(&entry.path().to_string_lossy())
                {
                    files.push(entry.path().to_path_buf());
                }
            }
        } else if is_image_name(&path.to_string_lossy()) {
            files.push(path.to_path_buf());
        } else {
            return Err(anyhow!("不支持的文件：{}", path.display()));
        }
        if files.is_empty() {
            return Err(anyhow!("目录里没有找到图片文件"));
        }
        let mut names: Vec<(String, PathBuf)> = files
            .into_iter()
            .map(|p| (p.to_string_lossy().to_string(), p))
            .collect();
        names.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        let page_names = names.iter().map(|(n, _)| n.clone()).collect();
        let files = names.into_iter().map(|(_, p)| p).collect();
        Ok(Self {
            meta: BookMeta {
                title: file_stem(path),
                path: path.to_string_lossy().to_string(),
                page_names,
            },
            files,
        })
    }
}

impl Book for DirBook {
    fn meta(&self) -> BookMeta {
        self.meta.clone()
    }
    fn page_count(&self) -> usize {
        self.files.len()
    }
    fn read_page(&mut self, index: usize) -> Result<RawPage> {
        let p = self
            .files
            .get(index)
            .ok_or_else(|| anyhow!("页码越界：{}", index))?;
        Ok(RawPage::Encoded(std::fs::read(p)?))
    }
}

// ---------------------------------------------------------------- RAR / CBR（外部命令）

/// 是否是需要外部命令解压的 RAR/CBR。
pub fn is_rar(path: &Path) -> bool {
    matches!(
        path.extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .as_deref(),
        Some("cbr" | "rar")
    )
}

/// 用系统里的 7z 或 unrar 解压到临时目录，返回该目录。
///
/// 调用方负责在不再需要时删除它（见 `cache::Loader` 的 `Drop`）。
pub fn extract_rar(path: &Path) -> Result<PathBuf> {
    let temp = std::env::temp_dir().join(format!(
        "windcomic-{}-{}",
        file_stem(path),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp)?;

    let mut done = false;
    if command_exists("7z") || command_exists("7z.exe") {
        let out = std::process::Command::new("7z")
            .args(["x", "-y", "-bso0", "-bsp0"])
            .arg(format!("-o{}", temp.display()))
            .arg(path)
            .output();
        done = matches!(out, Ok(o) if o.status.success())
            || matches!(std::process::Command::new("7z.exe")
                .args(["x", "-y", "-bso0", "-bsp0"])
                .arg(format!("-o{}", temp.display()))
                .arg(path)
                .output(), Ok(o) if o.status.success());
    }
    if !done && (command_exists("unrar") || command_exists("unrar.exe")) {
        let out = std::process::Command::new("unrar")
            .args(["x", "-y", "-inul"])
            .arg(path)
            .arg(format!("{}/", temp.display()))
            .output();
        done = matches!(out, Ok(o) if o.status.success());
    }
    if !done {
        let _ = std::fs::remove_dir_all(&temp);
        return Err(anyhow!(
            "打开 CBR/RAR 需要系统安装 7z 或 unrar（并加入 PATH）"
        ));
    }
    Ok(temp)
}

/// 解压到临时目录后按图片文件夹打开。
///
/// 仅供 `Book` 工厂使用；需要控制临时目录生命周期的调用方（`cache::Loader`）
/// 应改用 [`extract_rar`] 自己接管清理。
pub fn open_rar(path: &Path) -> Result<DirBook> {
    DirBook::open(&extract_rar(path)?)
}

fn command_exists(cmd: &str) -> bool {
    std::process::Command::new(cmd)
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.code().is_some())
        .unwrap_or(false)
}

// ---------------------------------------------------------------- 工厂

pub fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

pub fn open_book(path: &Path) -> Result<Box<dyn Book>> {
    if path.is_dir() {
        return Ok(Box::new(DirBook::open(path)?));
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "cbz" | "zip" => Ok(Box::new(ZipBook::open(path)?)),
        "cb7" | "7z" => Ok(Box::new(SevenZBook::open(path)?)),
        "pdf" => Ok(Box::new(crate::pdf::PdfBook::open(path)?)),
        "mobi" => Ok(Box::new(crate::mobi::MobiBook::open(path)?)),
        "epub" => Ok(Box::new(crate::epub::EpubBook::open(path)?)),
        "cbr" | "rar" => Ok(Box::new(open_rar(path)?)),
        _ => {
            if is_image_name(&path.to_string_lossy()) {
                Ok(Box::new(DirBook::open(path)?))
            } else {
                // 后缀异常时仍尝试按 zip 打开
                Ok(Box::new(ZipBook::open(path)?))
            }
        }
    }
}

// ---------------------------------------------------------------- 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 自然排序正确() {
        let mut v = vec!["10.jpg", "2.jpg", "1.jpg", "20.jpg", "3.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["1.jpg", "2.jpg", "3.jpg", "10.jpg", "20.jpg"]);
    }

    #[test]
    fn 自然排序处理混合字符() {
        assert_eq!(natural_cmp("page 2.png", "page 10.png"), Ordering::Less);
        assert_eq!(natural_cmp("a/a-2.png", "a/a-10.png"), Ordering::Less);
        assert_eq!(natural_cmp("01.jpg", "1.jpg"), Ordering::Equal);
    }

    #[test]
    fn 图片名判定() {
        assert!(is_image_name("foo/001.JPG"));
        assert!(is_image_name("002.png"));
        assert!(!is_image_name("__MACOSX/._001.jpg"));
        assert!(!is_image_name("info.txt"));
        assert!(!is_image_name(".hidden.png"));
    }

    #[test]
    fn rar后缀判定() {
        assert!(is_rar(Path::new("a.cbr")));
        assert!(is_rar(Path::new("A.RAR")));
        assert!(!is_rar(Path::new("a.cbz")));
        assert!(!is_rar(Path::new("a.zip")));
    }
}
