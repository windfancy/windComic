//! 命令行探针：不启动界面，直接打开一本书并报告索引耗时与解码结果。
//!
//! 用法：cargo run --release --example probe -- <文件路径>

use std::path::Path;
use std::time::Instant;

use windComic::cache::decode;
use windComic::source::open_book;

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("用法：probe <文件路径>");
        std::process::exit(1);
    };
    let t0 = Instant::now();
    let mut book = match open_book(Path::new(&path)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("打开失败：{}", e);
            std::process::exit(2);
        }
    };
    let meta = book.meta();
    println!("标题：{}", meta.title);
    println!("页数：{}", book.page_count());
    println!("建索引耗时：{:?}", t0.elapsed());

    let count = book.page_count();
    let probes = [0usize, count / 2, count.saturating_sub(1)];
    for i in probes {
        if i >= count {
            continue;
        }
        let t = Instant::now();
        match book.read_page(i) {
            Ok(raw) => match decode(raw, 1200, 0, false) {
                Ok(img) => println!(
                    "第 {}/{} 页：{}x{}，读取+解码 {:?}",
                    i + 1,
                    count,
                    img.w,
                    img.h,
                    t.elapsed()
                ),
                Err(e) => println!("第 {} 页解码失败：{}", i + 1, e),
            },
            Err(e) => println!("第 {} 页读取失败：{}", i + 1, e),
        }
    }
}
