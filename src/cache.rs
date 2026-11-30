//! 页面解码与缓存：双通道后台预取 + LRU 纹理缓存。
//!
//! - urgent 通道：当前要显示的页，后进先出（翻页时最新请求立即抢占，丢弃过期请求）
//! - prefetch 通道：预取相邻页与缩略图，先进先出，保证顺序推进

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

use anyhow::Result;
use egui::TextureHandle;
use image::imageops::FilterType;
use image::RgbaImage;
use lru::LruCache;

use crate::source::{extract_rar, file_stem, is_rar, open_book, BookMeta, RawPage};

pub const KIND_MAIN: u8 = 0;
pub const KIND_THUMB: u8 = 1;
pub const THUMB_WIDTH: u32 = 200;

pub struct DecodedImage {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Req {
    page: usize,
    target_w: u32,
    kind: u8,
    rotation: u8,
    night: bool,
    /// 发出请求时那一代解码参数，用于丢弃过期结果
    epoch: u64,
}

struct Reply {
    page: usize,
    kind: u8,
    epoch: u64,
    res: std::result::Result<DecodedImage, String>,
}

pub struct Loader {
    pub meta: BookMeta,
    pub page_count: usize,
    pub sizes: HashMap<usize, (u32, u32)>,
    pub errors: HashMap<usize, String>,
    pub cap_bytes: usize,
    urgent_tx: Sender<Req>,
    prefetch_tx: Sender<Req>,
    result_rx: Receiver<Reply>,
    main: LruCache<usize, (TextureHandle, usize)>,
    thumbs: LruCache<usize, (TextureHandle, usize)>,
    main_bytes: usize,
    thumb_bytes: usize,
    pending_main: HashSet<usize>,
    pending_thumb: HashSet<usize>,
    last_target_w: u32,
    last_rotation: u8,
    last_night: bool,
    /// RAR/CBR 解压出的临时目录，关闭书籍时删除
    rar_temp: Option<PathBuf>,
    /// 主图/缩略图当前解码参数的代号，变化时使在途结果过期
    main_epoch: u64,
    thumb_epoch: u64,
}

impl Loader {
    pub fn open(path: &Path) -> Result<Self> {
        // RAR/CBR 需要整包解压到临时目录：这里只解压一次，两个 worker 共享该
        // 目录（只读、无竞争）。此前每个 worker 各自解压一次，既重复劳动，
        // 又会因为共用「pid+书名」的目录名而互相覆盖。关闭书籍时由 Drop 清理。
        let rar_temp = if is_rar(path) {
            Some(extract_rar(path)?)
        } else {
            None
        };
        let source = rar_temp.clone().unwrap_or_else(|| path.to_path_buf());
        let book = open_book(&source)?;
        let mut meta = book.meta();
        if rar_temp.is_some() {
            // 目录书的标题是临时目录名，显示时还原成原始文件名
            meta.title = file_stem(path);
        }
        let page_count = book.page_count();
        let (urgent_tx, urgent_rx) = channel::<Req>();
        let (prefetch_tx, prefetch_rx) = channel::<Req>();
        let (result_tx, result_rx) = channel::<Reply>();

        spawn_worker(source.clone(), urgent_rx, result_tx.clone(), true)?;
        spawn_worker(source, prefetch_rx, result_tx, false)?;

        Ok(Self {
            meta,
            page_count,
            sizes: HashMap::new(),
            errors: HashMap::new(),
            cap_bytes: 512 * 1024 * 1024,
            urgent_tx,
            prefetch_tx,
            result_rx,
            main: LruCache::unbounded(),
            thumbs: LruCache::unbounded(),
            main_bytes: 0,
            thumb_bytes: 0,
            pending_main: HashSet::new(),
            pending_thumb: HashSet::new(),
            last_target_w: 0,
            last_rotation: 0,
            last_night: false,
            rar_temp,
            main_epoch: 0,
            thumb_epoch: 0,
        })
    }

    /// 每帧调用：接收后台解码结果并上传为 GPU 纹理
    pub fn update(&mut self, ctx: &egui::Context) {
        let mut processed = 0;
        while let Ok(reply) = self.result_rx.try_recv() {
            processed += 1;
            // 丢弃旋转/夜间/显示宽度变化之前发出的过期结果：它们按旧参数解码，
            // 插进缓存会显示成错误的样子。必须**先**比对代号再清 pending ——
            // 否则过期结果会把同名页的新请求的 pending 标记一起删掉。
            let current_epoch = if reply.kind == KIND_MAIN {
                self.main_epoch
            } else {
                self.thumb_epoch
            };
            if reply.epoch != current_epoch {
                continue;
            }
            if reply.kind == KIND_MAIN {
                self.pending_main.remove(&reply.page);
            } else {
                self.pending_thumb.remove(&reply.page);
            }
            match reply.res {
                Ok(img) => {
                    let bytes = img.rgba.len();
                    self.sizes.insert(reply.page, (img.w, img.h));
                    let tex = ctx.load_texture(
                        format!(
                            "{}-{}",
                            if reply.kind == KIND_MAIN { "p" } else { "t" },
                            reply.page
                        ),
                        egui::ColorImage::from_rgba_unmultiplied(
                            [img.w as usize, img.h as usize],
                            &img.rgba,
                        ),
                        egui::TextureOptions::LINEAR,
                    );
                    if reply.kind == KIND_MAIN {
                        // put 会覆盖同名页：先扣掉旧值，否则字节计数虚高
                        if let Some((_, old)) = self.main.put(reply.page, (tex, bytes)) {
                            self.main_bytes -= old;
                        }
                        self.main_bytes += bytes;
                        while self.main_bytes > self.cap_bytes {
                            match self.main.pop_lru() {
                                Some((_, (_, b))) => self.main_bytes -= b,
                                None => break,
                            }
                        }
                    } else {
                        if let Some((_, old)) = self.thumbs.put(reply.page, (tex, bytes)) {
                            self.thumb_bytes -= old;
                        }
                        self.thumb_bytes += bytes;
                        let cap = self.cap_bytes / 8;
                        while self.thumb_bytes > cap {
                            match self.thumbs.pop_lru() {
                                Some((_, (_, b))) => self.thumb_bytes -= b,
                                None => break,
                            }
                        }
                    }
                }
                Err(e) => {
                    self.errors.insert(reply.page, e);
                }
            }
            // 每帧最多处理若干结果，避免解码洪峰造成掉帧
            if processed >= 6 {
                break;
            }
        }
    }

    fn invalidate(&mut self) {
        self.main.clear();
        self.thumbs.clear();
        self.main_bytes = 0;
        self.thumb_bytes = 0;
        self.pending_main.clear();
        self.pending_thumb.clear();
        self.errors.clear();
        self.main_epoch += 1;
        self.thumb_epoch += 1;
    }

    fn sync_params(&mut self, target_w: u32, rotation: u8, night: bool) {
        if self.last_rotation != rotation || self.last_night != night {
            self.invalidate();
            self.last_rotation = rotation;
            self.last_night = night;
            self.last_target_w = target_w;
            return;
        }
        // 显示宽度变化较大时，旧尺寸纹理作废
        if self.last_target_w > 0
            && target_w > 0
            && ((target_w as i64 - self.last_target_w as i64).unsigned_abs() as f32)
                / self.last_target_w.max(1) as f32
                > 0.25
        {
            self.main.clear();
            self.main_bytes = 0;
            self.pending_main.clear();
            self.errors.clear();
            self.main_epoch += 1;
        }
        self.last_target_w = target_w;
    }

    /// 请求当前页（最高优先级）
    pub fn request_main(&mut self, page: usize, target_w: u32, rotation: u8, night: bool) {
        if page >= self.page_count {
            return;
        }
        self.sync_params(target_w, rotation, night);
        if self.main.contains(&page) || self.pending_main.contains(&page) {
            return;
        }
        self.pending_main.insert(page);
        let _ = self.urgent_tx.send(Req {
            page,
            target_w,
            kind: KIND_MAIN,
            rotation,
            night,
            epoch: self.main_epoch,
        });
    }

    /// 预取相邻页（低优先级，FIFO）
    pub fn prefetch(&mut self, page: usize, target_w: u32, rotation: u8, night: bool) {
        if page >= self.page_count {
            return;
        }
        if self.main.contains(&page) || self.pending_main.contains(&page) {
            return;
        }
        self.pending_main.insert(page);
        let _ = self.prefetch_tx.send(Req {
            page,
            target_w,
            kind: KIND_MAIN,
            rotation,
            night,
            epoch: self.main_epoch,
        });
    }

    pub fn request_thumb(&mut self, page: usize, rotation: u8, night: bool) {
        if page >= self.page_count {
            return;
        }
        if self.thumbs.contains(&page) || self.pending_thumb.contains(&page) {
            return;
        }
        self.pending_thumb.insert(page);
        let _ = self.prefetch_tx.send(Req {
            page,
            target_w: THUMB_WIDTH,
            kind: KIND_THUMB,
            rotation,
            night,
            epoch: self.thumb_epoch,
        });
    }

    pub fn texture(&self, page: usize) -> Option<&TextureHandle> {
        self.main.peek(&page).map(|(t, _)| t)
    }

    pub fn thumb(&self, page: usize) -> Option<&TextureHandle> {
        self.thumbs.peek(&page).map(|(t, _)| t)
    }

    pub fn set_capacity_mb(&mut self, mb: usize) {
        self.cap_bytes = mb.max(32) * 1024 * 1024;
        while self.main_bytes > self.cap_bytes {
            match self.main.pop_lru() {
                Some((_, (_, b))) => self.main_bytes -= b,
                None => break,
            }
        }
    }

    pub fn cached_bytes(&self) -> usize {
        self.main_bytes + self.thumb_bytes
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        // 关闭/换书时删除 RAR/CBR 解压出的临时目录。失败就留给系统临时区清理。
        if let Some(dir) = self.rar_temp.take() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

// ---------------------------------------------------------------- worker

fn spawn_worker(
    path: PathBuf,
    rx: Receiver<Req>,
    tx: Sender<Reply>,
    latest_only: bool,
) -> Result<()> {
    let mut book = open_book(&path)?;
    std::thread::Builder::new()
        .name(if latest_only { "cr-urgent" } else { "cr-prefetch" }.to_string())
        .spawn(move || loop {
            let mut req = match rx.recv() {
                Ok(r) => r,
                Err(_) => return,
            };
            if latest_only {
                while let Ok(newer) = rx.try_recv() {
                    req = newer;
                }
            }
            let res = book
                .read_page(req.page)
                .and_then(|raw| decode(raw, req.target_w, req.rotation, req.night))
                .map_err(|e| e.to_string());
            if tx
                .send(Reply {
                    page: req.page,
                    kind: req.kind,
                    epoch: req.epoch,
                    res,
                })
                .is_err()
            {
                return;
            }
        })?;
    Ok(())
}

pub fn decode(raw: RawPage, target_w: u32, rotation: u8, night: bool) -> Result<DecodedImage> {
    let img: RgbaImage = match raw {
        RawPage::Encoded(bytes) => image::load_from_memory(&bytes)?.to_rgba8(),
        RawPage::Rgba { w, h, data } => RgbaImage::from_raw(w, h, data)
            .ok_or_else(|| anyhow::anyhow!("PDF 像素数据尺寸不匹配"))?,
    };
    let img = match rotation {
        1 => image::imageops::rotate90(&img),
        2 => image::imageops::rotate180(&img),
        3 => image::imageops::rotate270(&img),
        _ => img,
    };
    let (w, h) = (img.width(), img.height());
    let mut out = resize_to(img, w, h, target_w);
    if night {
        for px in out.rgba.as_chunks_mut::<4>().0 {
            px[0] = 255 - px[0];
            px[1] = 255 - px[1];
            px[2] = 255 - px[2];
        }
    }
    Ok(out)
}

/// 解码后立刻缩到显示宽度：扫描本常有几千像素宽，全尺寸解码既慢又占内存
fn resize_to(img: RgbaImage, w: u32, h: u32, target_w: u32) -> DecodedImage {
    if target_w > 0 && w > target_w {
        let nh = (((h as f64) * (target_w as f64 / w as f64)).round() as u32).max(1);
        let out = image::imageops::resize(&img, target_w, nh, FilterType::Triangle);
        DecodedImage {
            w: target_w,
            h: nh,
            rgba: out.into_raw(),
        }
    } else {
        DecodedImage {
            w,
            h,
            rgba: img.into_raw(),
        }
    }
}

#[allow(dead_code)]
fn _assert_send<T: Send>(_: T) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 下采样按比例缩放() {
        let img = RgbaImage::from_pixel(1000, 500, image::Rgba([1, 2, 3, 255]));
        let out = resize_to(img, 1000, 500, 250);
        assert_eq!(out.w, 250);
        assert_eq!(out.h, 125);
        assert_eq!(out.rgba.len(), 250 * 125 * 4);
    }

    #[test]
    fn 目标宽度为零时保持原尺寸() {
        let img = RgbaImage::from_pixel(100, 50, image::Rgba([9, 9, 9, 255]));
        let out = resize_to(img, 100, 50, 0);
        assert_eq!((out.w, out.h), (100, 50));
    }

    #[test]
    fn 夜间模式反色只作用于rgb() {
        let img = RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]));
        let out = decode(RawPage::Rgba { w: 4, h: 4, data: img.into_raw() }, 0, 0, true).unwrap();
        assert_eq!(&out.rgba[0..4], &[245, 235, 225, 255]);
    }

    #[test]
    fn 旋转90度交换宽高() {
        let img = RgbaImage::from_pixel(20, 10, image::Rgba([1, 2, 3, 255]));
        let out = decode(RawPage::Rgba { w: 20, h: 10, data: img.into_raw() }, 0, 1, false).unwrap();
        assert_eq!((out.w, out.h), (10, 20));
    }

    /// 测试专用：不打开真实书籍，直接用通道构造一个 Loader。
    fn test_loader() -> (Loader, Sender<Reply>) {
        let (urgent_tx, _urgent_rx) = channel::<Req>();
        let (prefetch_tx, _prefetch_rx) = channel::<Req>();
        let (result_tx, result_rx) = channel::<Reply>();
        let loader = Loader {
            meta: BookMeta {
                title: String::from("t"),
                path: String::new(),
                page_names: Vec::new(),
            },
            page_count: 4,
            sizes: HashMap::new(),
            errors: HashMap::new(),
            cap_bytes: 512 * 1024 * 1024,
            urgent_tx,
            prefetch_tx,
            result_rx,
            main: LruCache::unbounded(),
            thumbs: LruCache::unbounded(),
            main_bytes: 0,
            thumb_bytes: 0,
            pending_main: HashSet::new(),
            pending_thumb: HashSet::new(),
            last_target_w: 0,
            last_rotation: 0,
            last_night: false,
            rar_temp: None,
            main_epoch: 0,
            thumb_epoch: 0,
        };
        (loader, result_tx)
    }

    fn rgba_reply(page: usize, epoch: u64, w: u32, h: u32) -> Reply {
        Reply {
            page,
            kind: KIND_MAIN,
            epoch,
            res: Ok(DecodedImage {
                w,
                h,
                rgba: vec![0u8; (w * h * 4) as usize],
            }),
        }
    }

    /// 同一页重复解码结果会 `put` 覆盖：字节计数必须只算最新一份，
    /// 否则缓存上限会被虚高值提前触发，把仍在用的页挤掉。
    #[test]
    fn 覆盖同名页时字节计数不虚高() {
        let (mut loader, tx) = test_loader();
        let ctx = egui::Context::default();
        tx.send(rgba_reply(0, 0, 10, 10)).unwrap();
        loader.update(&ctx);
        assert_eq!(loader.cached_bytes(), 10 * 10 * 4);
        tx.send(rgba_reply(0, 0, 10, 10)).unwrap();
        loader.update(&ctx);
        assert_eq!(loader.cached_bytes(), 10 * 10 * 4, "覆盖同名页不应累加");
        assert_eq!(loader.main.len(), 1);
    }

    /// 旋转/夜间切换后，旧参数的在途解码结果必须被丢弃，
    /// 否则界面会显示上一姿态的图。
    #[test]
    fn 过期代号的结果被丢弃() {
        let (mut loader, tx) = test_loader();
        let ctx = egui::Context::default();
        // 请求发出后参数变化（epoch 递增）
        loader.main_epoch = 1;
        tx.send(rgba_reply(0, 0, 10, 10)).unwrap();
        loader.update(&ctx);
        assert_eq!(loader.cached_bytes(), 0, "过期结果不应进入缓存");
        assert!(loader.texture(0).is_none());
        // 当前代号的结果正常进入
        tx.send(rgba_reply(0, 1, 10, 10)).unwrap();
        loader.update(&ctx);
        assert_eq!(loader.cached_bytes(), 10 * 10 * 4);
    }
}
