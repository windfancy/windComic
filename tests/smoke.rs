//! 集成冒烟测试：构造真实的 CBZ / 图片文件夹 / MOBI / EPUB，验证索引、排序与按页读取。

use std::io::Write;
use std::path::Path;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};

use windComic::source::open_book;
use windComic::source::RawPage;

fn png_bytes(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, Rgba(color));
    let mut buf = Vec::new();
    PngEncoder::new(&mut buf)
        .write_image(img.as_raw(), w, h, ExtendedColorType::Rgba8)
        .unwrap();
    buf
}

fn make_cbz(path: &Path, names: &[&str]) {
    let file = std::fs::File::create(path).unwrap();
    let mut zw = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    for name in names {
        zw.start_file(*name, opts).unwrap();
        zw.write_all(&png_bytes(40, 60, [200, 30, 30, 255])).unwrap();
    }
    zw.finish().unwrap();
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("windcomic-smoke-{}", tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn 打开cbz并按页序索引() {
    let dir = temp_dir("cbz");
    let cbz = dir.join("book.cbz");
    make_cbz(&cbz, &["010.png", "002.png", "001.png", "cover.jpg"]);

    let mut book = open_book(&cbz).unwrap();
    assert_eq!(book.page_count(), 4);
    assert_eq!(book.meta().page_names[0], "001.png");
    assert_eq!(book.meta().page_names[1], "002.png");
    assert_eq!(book.meta().page_names[2], "010.png", "自然排序：10 应排在 2 之后");
    assert_eq!(book.meta().page_names[3], "cover.jpg", "字母名排在数字页之后");
    assert_eq!(book.meta().title, "book");

    match book.read_page(0).unwrap() {
        RawPage::Encoded(b) => assert!(!b.is_empty(), "首页内容不应为空"),
        RawPage::Rgba { .. } => panic!("CBZ 页应为编码字节"),
    }
    assert!(book.read_page(99).is_err(), "越界页应返回错误");
}

#[test]
fn 打开图片文件夹() {
    let dir = temp_dir("dir");
    for name in ["b.png", "a.png", "c.png"] {
        std::fs::write(dir.join(name), png_bytes(20, 20, [10, 200, 10, 255])).unwrap();
    }
    std::fs::write(dir.join("readme.txt"), b"ignore me").unwrap();

    let mut book = open_book(&dir).unwrap();
    assert_eq!(book.page_count(), 3, "txt 不应算作页面");
    assert!(book.meta().page_names[0].replace('\\', "/").ends_with("a.png"));
    assert!(book.read_page(0).is_ok());
}

#[test]
fn 单张图片也能打开() {
    let dir = temp_dir("single");
    let file = dir.join("one.png");
    std::fs::write(&file, png_bytes(30, 30, [5, 5, 250, 255])).unwrap();
    let book = open_book(&file).unwrap();
    assert_eq!(book.page_count(), 1);
}

/// 造一个最小合法 MOBI（经典 MOBI 6）：PalmDB 头 + 书籍记录 + N 个 JPEG 图片记录 + EOF 记录。
fn write_mobi(path: &Path, images: usize) {
    let mut jpegs: Vec<Vec<u8>> = Vec::with_capacity(images);
    for i in 0..images {
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([(i as u8) * 20, 40, 60]));
        let mut buf = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90)
            .write_image(img.as_raw(), 8, 8, ExtendedColorType::Rgb8)
            .unwrap();
        jpegs.push(buf);
    }

    let rec0_len = 16 + 228;
    let mut rec_sizes = vec![rec0_len];
    for j in &jpegs {
        rec_sizes.push(j.len());
    }
    rec_sizes.push(0);
    let total = rec_sizes.len();
    let data_start = 78 + 8 * total;
    let mut offsets = Vec::with_capacity(total);
    let mut cur = data_start;
    for &sz in &rec_sizes {
        offsets.push(cur);
        cur += sz;
    }
    let mut buf = vec![0u8; cur];
    buf[0..8].copy_from_slice(b"TESTBOOK");
    buf[60..64].copy_from_slice(b"BOOK");
    buf[64..68].copy_from_slice(b"MOBI");
    buf[76..78].copy_from_slice(&(total as u16).to_be_bytes());
    for (i, &off) in offsets.iter().enumerate() {
        let base = 78 + 8 * i;
        buf[base..base + 4].copy_from_slice(&(off as u32).to_be_bytes());
    }
    buf[offsets[0]..offsets[0] + 2].copy_from_slice(&1u16.to_be_bytes());
    let mo = offsets[0] + 16;
    buf[mo..mo + 4].copy_from_slice(b"MOBI");
    buf[mo + 4..mo + 8].copy_from_slice(&228u32.to_be_bytes());
    buf[mo + 8..mo + 12].copy_from_slice(&2u32.to_be_bytes());
    for foff in (40..=76).step_by(4) {
        buf[offsets[0] + foff..offsets[0] + foff + 4]
            .copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    }
    buf[offsets[0] + 80..offsets[0] + 84]
        .copy_from_slice(&((1 + images) as u32).to_be_bytes());
    buf[offsets[0] + 108..offsets[0] + 112].copy_from_slice(&1u32.to_be_bytes());
    for (i, j) in jpegs.iter().enumerate() {
        let dst = offsets[1 + i];
        buf[dst..dst + j.len()].copy_from_slice(j);
    }
    std::fs::write(path, &buf).unwrap();
}

#[test]
fn 打开mobi并按记录顺序索引() {
    let dir = temp_dir("mobi");
    let mobi = dir.join("book.mobi");
    write_mobi(&mobi, 3);

    let mut book = open_book(&mobi).unwrap();
    assert_eq!(book.page_count(), 3, "3 张图片应有 3 页");
    assert_eq!(book.meta().title, "book");
    match book.read_page(0).unwrap() {
        RawPage::Encoded(b) => assert!(!b.is_empty(), "MOBI 页应为非空编码字节"),
        RawPage::Rgba { .. } => panic!("MOBI 页应为编码字节"),
    }
    assert!(book.read_page(9).is_err(), "越界页应返回错误");
}

/// 造一个最小 EPUB：container.xml + OPF + N 个章节（每章一张 JPEG）。
fn write_epub(path: &Path, pages: usize) {
    let file = std::fs::File::create(path).unwrap();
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
            "    <item id=\"p{i}\" href=\"p{i}.xhtml\" media-type=\"application/xhtml+xml\"/>\n"
        ));
        manifest.push_str(&format!(
            "    <item id=\"i{i}\" href=\"images/{i:03}.jpg\" media-type=\"image/jpeg\"/>\n"
        ));
        spine.push_str(&format!("    <itemref idref=\"p{i}\"/>\n"));
    }
    let opf = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<package xmlns=\"http://www.idpf.org/2007/opf\" version=\"2.0\">\n  <manifest>\n{manifest}  </manifest>\n  <spine>\n{spine}  </spine>\n</package>"
    );
    zw.start_file("OEBPS/content.opf", opts).unwrap();
    zw.write_all(opf.as_bytes()).unwrap();

    for i in 1..=pages {
        zw.start_file(format!("OEBPS/p{i}.xhtml"), opts).unwrap();
        let doc = format!(
            "<?xml version=\"1.0\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><div><img src=\"images/{i:03}.jpg\"/></div></body></html>"
        );
        zw.write_all(doc.as_bytes()).unwrap();
        zw.start_file(format!("OEBPS/images/{i:03}.jpg"), opts)
            .unwrap();
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([(i as u8) * 20, 40, 60]));
        let mut buf = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90)
            .write_image(img.as_raw(), 8, 8, ExtendedColorType::Rgb8)
            .unwrap();
        zw.write_all(&buf).unwrap();
    }
    zw.finish().unwrap();
}

#[test]
fn 打开epub并按spine顺序索引() {
    let dir = temp_dir("epub");
    let epub = dir.join("book.epub");
    write_epub(&epub, 3);

    let mut book = open_book(&epub).unwrap();
    assert_eq!(book.page_count(), 3, "应按 spine 抽出 3 张图");
    assert_eq!(book.meta().title, "book");
    match book.read_page(0).unwrap() {
        RawPage::Encoded(b) => assert!(!b.is_empty(), "EPUB 页应为非空编码字节"),
        RawPage::Rgba { .. } => panic!("EPUB 页应为编码字节"),
    }
    assert!(book.read_page(9).is_err(), "越界页应返回错误");
}

#[test]
fn 解码后缩放到显示宽度() {
    let img = RgbaImage::from_pixel(2000, 1000, Rgba([1, 2, 3, 255]));
    let out = windComic::cache::decode(
        RawPage::Rgba {
            w: 2000,
            h: 1000,
            data: img.into_raw(),
        },
        500,
        0,
        false,
    )
    .unwrap();
    assert_eq!((out.w, out.h), (500, 250));
}
