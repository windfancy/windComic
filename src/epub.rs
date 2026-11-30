//! EPUB 支持：按 spine（阅读顺序）收集章节里的图片，作为页面。
//!
//! EPUB 本身就是 zip：解出 `META-INF/container.xml` → OPF 清单，按 spine 顺序
//! 遍历章节文档收集 `<img>` / `<image>` 引用。纯 Rust 实现，不依赖外部工具。
//! 阅读（本模块的 [`EpubBook`]）与格式转换（`crate::convert` 的 EPUB 分支）
//! 共用同一套解析逻辑。
//!
//! 打开时只解析目录与清单（不解码任何图片），翻页时按条目名从归档里取字节，
//! 与 CBZ 一样走后面的按显示宽度下采样 + 预取缓存。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::source::{Book, BookMeta, RawPage, file_stem, is_image_name, natural_cmp};

type ZipReader = zip::ZipArchive<BufReader<File>>;

pub struct EpubBook {
    archive: ZipReader,
    meta: BookMeta,
    /// 章节里一张图都没引用，退化为「清单里全部图片按自然顺序」
    manifest_fallback: bool,
}

impl EpubBook {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
        let (pages, manifest_fallback) = collect_pages(&mut archive)?;
        if pages.is_empty() {
            bail!("EPUB 里没有找到任何图片（可能是纯文字书）");
        }
        Ok(Self {
            meta: BookMeta {
                title: file_stem(path),
                path: path.to_string_lossy().to_string(),
                page_names: pages,
            },
            archive,
            manifest_fallback,
        })
    }

    /// 是否走了「章节无图片引用 → 清单全部图片」的退化路径（转换日志据此提示）。
    pub fn manifest_fallback(&self) -> bool {
        self.manifest_fallback
    }
}

impl Book for EpubBook {
    fn meta(&self) -> BookMeta {
        self.meta.clone()
    }
    fn page_count(&self) -> usize {
        self.meta.page_names.len()
    }
    fn read_page(&mut self, index: usize) -> Result<RawPage> {
        let name = self
            .meta
            .page_names
            .get(index)
            .ok_or_else(|| anyhow!("页码越界：{index}"))?
            .clone();
        let mut f = self
            .archive
            .by_name(&name)
            .map_err(|_| anyhow!("压缩包里没有 {name}"))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        if buf.is_empty() {
            return Err(anyhow!("该页内容为空"));
        }
        Ok(RawPage::Encoded(buf))
    }
}

// ---------------------------------------------------------------- 目录解析

/// 收集页序：返回（zip 条目名列表，是否走了清单退化路径）。
///
/// 只保留归档里确实存在的条目 —— 章节里的失效引用不能算作页面，
/// 否则页数虚高、翻到那页必然报错。
fn collect_pages(zip: &mut ZipReader) -> Result<(Vec<String>, bool)> {
    let opf = find_opf_path(zip)?;
    let opf_dir = dir_of(&opf);
    let opf_text = read_text(zip, &opf)?;
    let (manifest, spine) = parse_opf(&opf_text)?;

    // 按 spine（阅读顺序）遍历章节，收集其中的图片引用
    let mut refs: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for idref in &spine {
        let Some(item) = manifest.get(idref) else {
            continue;
        };
        let doc_path = join_norm(&opf_dir, &item.href);
        let Ok(doc) = read_text(zip, &doc_path) else {
            continue;
        };
        let base = dir_of(&doc_path);
        for r in image_refs_in(&doc) {
            let full = join_norm(&base, &r);
            if seen.insert(full.clone()) {
                refs.push(full);
            }
        }
    }

    // 章节里一张图都没有（纯文字书，或章节用 CSS 背景图）时，
    // 退化为「清单里所有图片条目按文件名自然排序」。
    let mut manifest_fallback = false;
    if refs.is_empty() {
        manifest_fallback = true;
        let mut all: Vec<String> = manifest
            .values()
            .filter(|it| it.media_type.starts_with("image/") || is_image_name(&it.href))
            .map(|it| join_norm(&opf_dir, &it.href))
            .collect();
        all.sort_by(|a, b| natural_cmp(a, b));
        refs = all;
    }

    refs.retain(|r| zip.by_name(r).is_ok());
    Ok((refs, manifest_fallback))
}

fn read_bytes(zip: &mut ZipReader, name: &str) -> Result<Vec<u8>> {
    let mut f = zip
        .by_name(name)
        .map_err(|_| anyhow!("压缩包里没有 {}", name))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_text(zip: &mut ZipReader, name: &str) -> Result<String> {
    let bytes = read_bytes(zip, name)?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

/// 找 OPF 路径：优先 `container.xml` 的 `full-path`，找不到就取第一个 `.opf`。
fn find_opf_path(zip: &mut ZipReader) -> Result<String> {
    let mut names: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        if let Some(f) = zip.name_for_index(i) {
            names.push(f.to_string());
        }
    }
    // 先按 container.xml 找，找不到再退化为「第一个 .opf」；
    // 用 match 串起 Option 而不是嵌套 if，避免 clippy 的 collapsible_if
    let container = names
        .iter()
        .find(|n| n.to_lowercase().ends_with("container.xml"))
        .cloned();
    let declared = match container {
        Some(c) => read_text(zip, &c)
            .ok()
            .and_then(|text| container_rootfile(&text)),
        None => None,
    };
    if let Some(p) = declared {
        if names.iter().any(|n| n == &p) {
            return Ok(p);
        }
        // 大小写不完全一致时按忽略大小写再找一次
        let lower = p.to_lowercase();
        if let Some(real) = names.iter().find(|n| n.to_lowercase() == lower) {
            return Ok(real.clone());
        }
    }
    names
        .into_iter()
        .find(|n| n.to_lowercase().ends_with(".opf"))
        .ok_or_else(|| anyhow!("不是有效的 EPUB：找不到 OPF 清单文件"))
}

fn container_rootfile(text: &str) -> Option<String> {
    let mut r = Reader::from_str(text);
    r.config_mut().check_end_names = false;
    loop {
        match r.read_event() {
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let full_path = if e.local_name().as_ref() == b"rootfile" {
                    attr_value(&e, "full-path")
                } else {
                    None
                };
                if let Some(v) = full_path {
                    return Some(v);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    None
}

struct OpfItem {
    href: String,
    media_type: String,
}

fn parse_opf(text: &str) -> Result<(HashMap<String, OpfItem>, Vec<String>)> {
    let mut manifest: HashMap<String, OpfItem> = HashMap::new();
    let mut spine: Vec<String> = Vec::new();
    let mut r = Reader::from_str(text);
    r.config_mut().check_end_names = false;
    loop {
        match r.read_event() {
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                b"item" => {
                    let id = attr_value(&e, "id").unwrap_or_default();
                    let href = attr_value(&e, "href").unwrap_or_default();
                    let mt = attr_value(&e, "media-type").unwrap_or_default();
                    if !id.is_empty() && !href.is_empty() {
                        manifest.insert(
                            id,
                            OpfItem {
                                href: percent_decode(&href),
                                media_type: mt,
                            },
                        );
                    }
                }
                b"itemref" => {
                    if let Some(idref) = attr_value(&e, "idref") {
                        spine.push(idref);
                    }
                }
                _ => {}
            },
            Ok(_) => {}
            Err(_) => break,
        }
    }
    if manifest.is_empty() {
        bail!("OPF 里没有 manifest 条目");
    }
    Ok((manifest, spine))
}

/// 从章节 XHTML 里按顺序取出图片引用（`img/@src`、`image/@href`，含 `xlink:href`）
fn image_refs_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut r = Reader::from_str(text);
    r.config_mut().check_end_names = false;
    loop {
        match r.read_event() {
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let tag = e.local_name().as_ref().to_vec();
                if tag == b"img" || tag == b"image" {
                    for a in e.attributes().filter_map(|a| a.ok()) {
                        // `xlink:href` 的 local_name 就是 `href`
                        let k = a.key.local_name().as_ref().to_vec();
                        if k == b"src" || k == b"href" {
                            let v = String::from_utf8_lossy(&a.value).trim().to_string();
                            if !v.is_empty() && !v.starts_with("data:") {
                                out.push(percent_decode(&v));
                            }
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    out
}

fn attr_value(e: &BytesStart, key: &str) -> Option<String> {
    for a in e.attributes().filter_map(|a| a.ok()) {
        if a.key.local_name().as_ref() == key.as_bytes() {
            return Some(String::from_utf8_lossy(&a.value).to_string());
        }
    }
    None
}

/// `%20` 之类还原成真实字符（`Cargo.toml` 里没加 percent-encoding 依赖，这里够用）
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(hi), Some(lo)) => Some(hi * 16 + lo),
                _ => None,
            }
        } else {
            None
        };
        if let Some(v) = decoded {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// zip 内的相对路径拼接，处理 `.` / `..`（不依赖文件系统，纯字符串运算）
fn join_norm(base: &str, rel: &str) -> String {
    let mut segs: Vec<&str> = if base.is_empty() {
        Vec::new()
    } else {
        base.split('/').filter(|s| !s.is_empty()).collect()
    };
    for s in rel.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    segs.join("/")
}

fn dir_of(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => p[..i].to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_jpeg(seed: u8) -> Vec<u8> {
        let (w, h) = (8u32, 8u32);
        let mut img = image::RgbImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([x as u8 * 30 + seed * 10, y as u8 * 30, 128]);
        }
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90);
        enc.encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        buf
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("windcomic-epub-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 造一个最小 EPUB：container.xml + OPF + N 个章节（每章一张图）。
    /// `chapter_has_img=false` 时章节里不放 `<img>`，用于验证清单退化路径。
    fn write_epub(path: &Path, pages: usize, chapter_has_img: bool) {
        let file = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        zw.start_file("mimetype", opts).unwrap();
        zw.write_all(b"application/epub+zip").unwrap();

        zw.start_file("META-INF/container.xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#,
        )
        .unwrap();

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
        zw.start_file("OEBPS/content.opf", opts).unwrap();
        zw.write_all(opf.as_bytes()).unwrap();

        for i in 1..=pages {
            zw.start_file(format!("OEBPS/p{i}.xhtml"), opts).unwrap();
            let body = if chapter_has_img {
                format!(r#"<div><img src="images/{i:03}.jpg" alt="page {i}"/></div>"#)
            } else {
                String::from("<p>只有文字，没有图片</p>")
            };
            let doc = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body>
{body}
</body></html>"#
            );
            zw.write_all(doc.as_bytes()).unwrap();

            zw.start_file(format!("OEBPS/images/{i:03}.jpg"), opts).unwrap();
            zw.write_all(&make_jpeg(i as u8)).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn 打开epub并按spine顺序索引() {
        let d = tmpdir("spine");
        let path = d.join("book.epub");
        write_epub(&path, 4, true);

        let mut book = EpubBook::open(&path).unwrap();
        assert_eq!(book.page_count(), 4, "应按 spine 抽出 4 张图");
        assert_eq!(book.meta().title, "book");
        assert!(!book.manifest_fallback(), "章节有图片引用，不应走退化路径");
        match book.read_page(0).unwrap() {
            RawPage::Encoded(b) => assert!(!b.is_empty()),
            RawPage::Rgba { .. } => panic!("EPUB 页应为编码字节"),
        }
        assert!(book.read_page(9).is_err(), "越界页应返回错误");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 章节无图片时退化为清单全部图片() {
        let d = tmpdir("fallback");
        let path = d.join("book.epub");
        write_epub(&path, 3, false);

        let book = EpubBook::open(&path).unwrap();
        assert_eq!(book.page_count(), 3, "应退化为清单里的 3 张图片");
        assert!(book.manifest_fallback(), "应标记走了退化路径");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 纯文字epub给出明确错误() {
        let d = tmpdir("textonly");
        let path = d.join("book.epub");
        write_text_only_epub(&path);
        let err = EpubBook::open(&path)
            .err()
            .expect("应当失败")
            .to_string();
        assert!(err.contains("没有找到任何图片"), "错误应说明没有图片：{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 一份合法的纯文字 EPUB：清单里有 xhtml（spine 正常），但没有任何图片条目。
    fn write_text_only_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("mimetype", opts).unwrap();
        zw.write_all(b"application/epub+zip").unwrap();
        zw.start_file("META-INF/container.xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#,
        )
        .unwrap();
        let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata><title>纯文字</title></metadata>
  <manifest>
    <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
        zw.start_file("OEBPS/content.opf", opts).unwrap();
        zw.write_all(opf.as_bytes()).unwrap();
        zw.start_file("OEBPS/c1.xhtml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><p>只有文字</p></body></html>"#
                .as_bytes(),
        )
        .unwrap();
        zw.finish().unwrap();
    }

    #[test]
    fn url解码() {
        assert_eq!(percent_decode("a%20b.jpg"), "a b.jpg");
        assert_eq!(percent_decode("%E4%B8%AD.jpg"), "中.jpg");
        assert_eq!(percent_decode("plain.jpg"), "plain.jpg");
        // 不完整的转义原样保留
        assert_eq!(percent_decode("a%2"), "a%2");
    }

    #[test]
    fn 相对路径规范化() {
        assert_eq!(join_norm("OEBPS", "images/1.jpg"), "OEBPS/images/1.jpg");
        assert_eq!(
            join_norm("OEBPS/text", "../images/1.jpg"),
            "OEBPS/images/1.jpg"
        );
        assert_eq!(join_norm("", "a/b.jpg"), "a/b.jpg");
        assert_eq!(join_norm("OEBPS", "./1.jpg"), "OEBPS/1.jpg");
    }

    #[test]
    fn 取目录部分() {
        assert_eq!(dir_of("OEBPS/content.opf"), "OEBPS");
        assert_eq!(dir_of("content.opf"), "");
    }
}
