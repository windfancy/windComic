//! MOBI 支持：从 PalmDB / MOBI 容器里取出嵌入的图片，按记录顺序作为页面。
//!
//! 只支持经典 MOBI 6；KF8 / AZW3 内核（mobiType=258）会被明确拒绝。
//! 纯 Rust 实现，不依赖外部工具。阅读（本模块的 [`MobiBook`]）与格式转换
//! （`crate::convert` 的 MOBI 分支）共用同一套解析逻辑。
//!
//! 与 ZIP 类格式不同，MOBI 没有可廉价随机寻址的中央目录，因此打开时把整份
//! 文件读进内存并解析 PDB 记录表，之后按页切片返回。

use std::path::Path;

use anyhow::{anyhow, bail, Result};

use crate::source::{ext_from_magic, file_stem, Book, BookMeta, RawPage};

pub struct MobiBook {
    /// 整份文件内容（记录表指向的区间都在这里面）
    data: Vec<u8>,
    /// 每一页在 `data` 里的区间 `[start, end)`，顺序即页序
    pages: Vec<(usize, usize)>,
    meta: BookMeta,
}

impl MobiBook {
    pub fn open(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)?;
        let records = parse_pdb(&data)?;
        let rec0 = records
            .first()
            .ok_or_else(|| anyhow!("MOBI 文件缺少记录 0（书籍记录）"))?;
        let img_records = mobi_image_records(&data[rec0.0..rec0.1], records.len())?;

        // 图片记录区间里可能混有字体/音频等资源，空记录（EOF）也要排除：
        // 只保留文件头能识别为图片的记录，保证页数与页序都对应真实图片。
        let mut pages = Vec::new();
        let mut page_names = Vec::new();
        for idx in img_records {
            let (start, end) = records[idx];
            if start == end {
                continue;
            }
            if ext_from_magic(&data[start..end]).is_none() {
                continue;
            }
            pages.push((start, end));
            page_names.push(format!("第 {} 页", pages.len()));
        }
        if pages.is_empty() {
            bail!("MOBI 里没有找到图片（可能是纯文字书，或使用了不支持的图片编码）");
        }
        Ok(Self {
            meta: BookMeta {
                title: file_stem(path),
                path: path.to_string_lossy().to_string(),
                page_names,
            },
            data,
            pages,
        })
    }
}

impl Book for MobiBook {
    fn meta(&self) -> BookMeta {
        self.meta.clone()
    }
    fn page_count(&self) -> usize {
        self.pages.len()
    }
    fn read_page(&mut self, index: usize) -> Result<RawPage> {
        let (start, end) = *self
            .pages
            .get(index)
            .ok_or_else(|| anyhow!("页码越界：{index}"))?;
        Ok(RawPage::Encoded(self.data[start..end].to_vec()))
    }
}

// ---------------------------------------------------------------- PalmDB / MOBI 解析

/// 大端读取 u16 / u32（MOBI 全是大端字节序）
fn be_u16(b: &[u8], off: usize) -> Result<u16> {
    let s = b
        .get(off..off + 2)
        .ok_or_else(|| anyhow!("读取越界（u16 @ {off}）"))?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(b: &[u8], off: usize) -> Result<u32> {
    let s = b
        .get(off..off + 4)
        .ok_or_else(|| anyhow!("读取越界（u32 @ {off}）"))?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// 解析 PalmDB（PDB）容器，返回每条记录的数据区间 `[start, end)`。
///
/// PDB 头固定 78 字节，随后是「记录偏移表」，每条记录 8 字节：
/// 4 字节偏移（大端）+ 1 字节属性 + 3 字节 uid。记录 `i` 的数据区间是
/// `[offset[i], offset[i+1])`，最后一条到文件末尾。返回区间而不是切片，
/// 是为了让 [`MobiBook`] 能自己持有文件内容（避免自引用结构）。
fn parse_pdb(data: &[u8]) -> Result<Vec<(usize, usize)>> {
    if data.len() < 78 {
        bail!("文件过小，不是有效的 PalmDB/MOBI 容器");
    }
    let typ = data.get(60..64).ok_or_else(|| anyhow!("PDB 头越界"))?;
    if typ != b"BOOK" {
        bail!("不是 MOBI 文件（type 字段不是 BOOK）");
    }
    let creator = data.get(64..68).ok_or_else(|| anyhow!("PDB 头越界"))?;
    if creator != b"MOBI" {
        bail!("不是 MOBI 文件（creator 字段不是 MOBI）");
    }
    let num_records = be_u16(data, 76)? as usize;
    if num_records == 0 {
        bail!("PDB 记录数为 0，不是有效文件");
    }
    let mut offsets = Vec::with_capacity(num_records);
    for i in 0..num_records {
        let base = 78 + 8 * i;
        offsets.push(be_u32(data, base)? as usize);
    }
    let mut records = Vec::with_capacity(num_records);
    for i in 0..num_records {
        let start = offsets[i];
        let end = if i + 1 < num_records {
            offsets[i + 1]
        } else {
            data.len()
        };
        if start > end || end > data.len() {
            bail!("PDB 记录 {i} 偏移非法（{start}..{end}）");
        }
        records.push((start, end));
    }
    Ok(records)
}

/// 从书籍记录（record 0）里算出「图片记录」的区间索引。
///
/// MOBI 头紧跟在 16 字节 PalmDOC 头之后，关键字段（绝对偏移，相对 record 0）：
/// - `20..24`  头部长度
/// - `24..28`  mobi 类型（`0x102` = KF8/AZW3，当前不支持）
/// - `80..84`  首个非书籍记录索引
/// - `108..112` 首个图片记录索引
///
/// 图片记录即 `[first_image, first_non_book)`；若没有非书籍索引标记，
/// 则一路取到记录表末尾（末尾的 EOF 记录由调用方按空区间跳过）。
fn mobi_image_records(rec0: &[u8], num_records: usize) -> Result<Vec<usize>> {
    if rec0.len() < 144 {
        bail!("MOBI 书籍记录过短，无法容纳 MOBI 头");
    }
    if rec0.get(16..20) != Some(b"MOBI") {
        bail!("记录 0 不是 MOBI 头（缺少 MOBI 标识）");
    }
    let compression = be_u16(rec0, 0)?;
    if !matches!(compression, 1 | 2 | 17480) {
        // 1=无压缩, 2=PalmDOC, 17480=HUFF/CDIC
        bail!("不支持的 MOBI 压缩方式 {compression}");
    }
    let encryption = be_u16(rec0, 12)?;
    if encryption != 0 {
        bail!("加密的 MOBI 无法提取图片（加密类型 {encryption}）");
    }
    let mobi_type = be_u32(rec0, 24)?;
    if mobi_type == 0x102 {
        bail!(
            "检测到 KF8/AZW3 封装（mobiType=258）。当前版本仅支持经典 MOBI 6，请使用其它方式导出图片版再打开"
        );
    }
    let first_image = be_u32(rec0, 108)? as usize;
    let first_non_book = be_u32(rec0, 80)? as usize;
    let end = if first_non_book != 0xFFFF_FFFF
        && first_non_book > first_image
        && first_non_book <= num_records
    {
        first_non_book
    } else {
        num_records
    };
    if first_image >= end || first_image >= num_records {
        return Ok(Vec::new());
    }
    Ok((first_image..end).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一张 8×8 的纯 JPEG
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
        let d = std::env::temp_dir().join(format!("windcomic-mobi-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 造一个最小合法 MOBI：PalmDB 头 + 书籍记录 + N 个图片记录 + 0 字节 EOF 记录。
    fn write_mobi(path: &Path, images: &[Vec<u8>], mobi_type: u32) -> Result<()> {
        let rec0_len = 16 + 228; // PalmDOC 头(16) + MOBI 头(228)
        let mut rec_sizes = vec![rec0_len];
        for img in images {
            rec_sizes.push(img.len());
        }
        rec_sizes.push(0); // EOF
        let total_records = rec_sizes.len();
        let data_start = 78 + 8 * total_records;
        let mut offsets = Vec::with_capacity(total_records);
        let mut cur = data_start;
        for &sz in &rec_sizes {
            offsets.push(cur);
            cur += sz;
        }
        let mut buf = vec![0u8; cur];
        let name = b"TESTBOOK";
        buf[0..name.len()].copy_from_slice(name);
        buf[60..64].copy_from_slice(b"BOOK");
        buf[64..68].copy_from_slice(b"MOBI");
        buf[76..78].copy_from_slice(&(total_records as u16).to_be_bytes());
        for (i, &off) in offsets.iter().enumerate() {
            let base = 78 + 8 * i;
            buf[base..base + 4].copy_from_slice(&(off as u32).to_be_bytes());
        }
        // PalmDOC 头：压缩=1 无，加密=0
        buf[offsets[0]..offsets[0] + 2].copy_from_slice(&1u16.to_be_bytes());
        let mo = offsets[0] + 16;
        buf[mo..mo + 4].copy_from_slice(b"MOBI");
        buf[mo + 4..mo + 8].copy_from_slice(&228u32.to_be_bytes());
        buf[mo + 8..mo + 12].copy_from_slice(&mobi_type.to_be_bytes());
        buf[mo + 12..mo + 16].copy_from_slice(&65001u32.to_be_bytes());
        buf[mo + 20..mo + 24].copy_from_slice(&6u32.to_be_bytes());
        for foff in (40..=76).step_by(4) {
            buf[offsets[0] + foff..offsets[0] + foff + 4]
                .copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        }
        let first_non_book = (1 + images.len()) as u32;
        buf[offsets[0] + 80..offsets[0] + 84].copy_from_slice(&first_non_book.to_be_bytes());
        buf[offsets[0] + 108..offsets[0] + 112].copy_from_slice(&1u32.to_be_bytes());
        for (i, img) in images.iter().enumerate() {
            let dst = offsets[1 + i];
            buf[dst..dst + img.len()].copy_from_slice(img);
        }
        std::fs::write(path, &buf)?;
        Ok(())
    }

    #[test]
    fn 打开mobi并按记录顺序索引() {
        let d = tmpdir("index");
        let path = d.join("book.mobi");
        let imgs: Vec<Vec<u8>> = (0..3).map(make_jpeg).collect();
        write_mobi(&path, &imgs, 2).unwrap();

        let mut book = MobiBook::open(&path).unwrap();
        assert_eq!(book.page_count(), 3);
        assert_eq!(book.meta().title, "book");
        assert_eq!(book.meta().page_names, vec!["第 1 页", "第 2 页", "第 3 页"]);
        match book.read_page(0).unwrap() {
            RawPage::Encoded(b) => assert_eq!(b, imgs[0], "首页应是第一张图片的原始字节"),
            RawPage::Rgba { .. } => panic!("MOBI 页应为编码字节"),
        }
        assert!(book.read_page(9).is_err(), "越界页应返回错误");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 图片记录区间里混入非图片资源时必须被跳过，不能算成页。
    #[test]
    fn 非图片记录被跳过() {
        let d = tmpdir("mixed");
        let path = d.join("book.mobi");
        let mut records = vec![make_jpeg(0)];
        records.push(b"not an image at all".to_vec()); // 字体/音频之类的资源
        records.push(make_jpeg(1));
        write_mobi(&path, &records, 2).unwrap();

        let book = MobiBook::open(&path).unwrap();
        assert_eq!(book.page_count(), 2, "非图片记录不应计入页数");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn kf8被明确拒绝() {
        let d = tmpdir("kf8");
        let path = d.join("book.mobi");
        write_mobi(&path, &[make_jpeg(0)], 0x102).unwrap();
        let err = MobiBook::open(&path).err().expect("应当失败").to_string();
        assert!(
            err.contains("KF8") || err.contains("AZW3"),
            "KF8 应被明确拒绝：{err}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 纯文字书给出明确错误() {
        let d = tmpdir("textonly");
        let path = d.join("book.mobi");
        write_mobi(&path, &[], 2).unwrap();
        let err = MobiBook::open(&path).err().expect("应当失败").to_string();
        assert!(err.contains("没有找到图片"), "错误应说明没有图片：{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 非book类型被拒绝() {
        let d = tmpdir("notbook");
        let path = d.join("x.mobi");
        // 只有 78 字节以上、但 type 不是 BOOK
        let mut buf = vec![0u8; 200];
        buf[60..64].copy_from_slice(b"TEXt");
        std::fs::write(&path, &buf).unwrap();
        let err = MobiBook::open(&path).err().expect("应当失败").to_string();
        assert!(err.contains("BOOK"), "错误应说明不是 BOOK：{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn 记录偏移越界被拒绝() {
        // 构造 num_records 声称很多、但偏移表超出文件长度的情况
        let mut buf = vec![0u8; 90];
        buf[60..64].copy_from_slice(b"BOOK");
        buf[64..68].copy_from_slice(b"MOBI");
        buf[76..78].copy_from_slice(&20u16.to_be_bytes()); // 声称 20 条记录
        // 偏移表从 78 开始，每条 8 字节 → 需要 78+160 字节，这里只有 90
        let err = parse_pdb(&buf).unwrap_err().to_string();
        assert!(err.contains("越界"), "应报告读取越界：{err}");
    }
}
