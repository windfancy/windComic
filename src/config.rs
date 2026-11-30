//! 配置、最近阅读、书签的持久化。纯文本 key=value，删除即恢复默认。

use std::collections::HashMap;
use std::path::PathBuf;

use crate::convert::{ConvertConfig, OutImage, ZipLevel};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    Single = 0,
    Double = 1,
    Continuous = 2,
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub view_mode: ViewMode,
    pub manga_order: bool,
    pub first_page_alone: bool,
    pub downsample: bool,
    pub cache_mb: usize,
    pub thumb_width: f32,
    pub window: (f32, f32),
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            view_mode: ViewMode::Single,
            manga_order: false,
            first_page_alone: true,
            downsample: true,
            cache_mb: 512,
            thumb_width: 170.0,
            window: (1280.0, 860.0),
        }
    }
}

pub struct RecentEntry {
    pub path: String,
    pub page: usize,
}

pub struct Config {
    pub settings: Settings,
    pub recent: Vec<RecentEntry>,
    pub bookmarks: HashMap<String, Vec<usize>>,
    /// 格式转换（PDF/EPUB/PDG/DjVu → CBZ）的参数
    pub convert: ConvertConfig,
    file: PathBuf,
}

impl Config {
    pub fn load() -> Self {
        let file = config_file();
        let mut cfg = Self {
            settings: Settings::default(),
            recent: Vec::new(),
            bookmarks: HashMap::new(),
            convert: ConvertConfig::default(),
            file,
        };
        // 应用改名（comic-reader → windComic）后配置目录也换了名字。
        // 老用户磁盘上的配置还在旧目录里 —— 不搬过去的话，用户会以为
        // 「设置被清空了」（书签、最近阅读、转换参数全丢）。
        migrate_legacy_config(&cfg.file);
        if let Ok(text) = std::fs::read_to_string(&cfg.file) {
            cfg.parse(&text);
        }
        cfg
    }

    pub fn save(&self) {
        let mut out = String::from("# windComic 配置\n");
        out.push_str(&format!("setting.view_mode={}\n", self.settings.view_mode as u8));
        out.push_str(&format!(
            "setting.manga_order={}\n",
            if self.settings.manga_order { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "setting.first_page_alone={}\n",
            if self.settings.first_page_alone { 1 } else { 0 }
        ));
        out.push_str(&format!(
            "setting.downsample={}\n",
            if self.settings.downsample { 1 } else { 0 }
        ));
        out.push_str(&format!("setting.cache_mb={}\n", self.settings.cache_mb));
        out.push_str(&format!("setting.thumb_width={}\n", self.settings.thumb_width));
        out.push_str(&format!(
            "setting.window={}x{}\n",
            self.settings.window.0, self.settings.window.1
        ));
        for (i, r) in self.recent.iter().enumerate() {
            out.push_str(&format!("recent.{}={}|{}\n", i, r.path, r.page));
        }
        let mut keys: Vec<&String> = self.bookmarks.keys().collect();
        keys.sort();
        for k in keys {
            let v: Vec<String> = self.bookmarks[k].iter().map(|p| p.to_string()).collect();
            out.push_str(&format!("bookmark.{}={}\n", k, v.join(",")));
        }
        out.push_str(&convert_to_text(&self.convert));
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.file, out);
    }

    fn parse(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            // 转换参数单独处理，避免与 settings 的可变借用纠缠
            if let Some(rest) = key.strip_prefix("convert.") {
                apply_convert(&mut self.convert, rest, value);
                continue;
            }
            let s = &mut self.settings;
            match key {
                "setting.view_mode" => {
                    s.view_mode = match value {
                        "1" => ViewMode::Double,
                        "2" => ViewMode::Continuous,
                        _ => ViewMode::Single,
                    }
                }
                "setting.manga_order" => s.manga_order = value == "1",
                "setting.first_page_alone" => s.first_page_alone = value == "1",
                "setting.downsample" => s.downsample = value == "1",
                "setting.cache_mb" => {
                    if let Ok(v) = value.parse() {
                        s.cache_mb = v
                    }
                }
                "setting.thumb_width" => {
                    if let Ok(v) = value.parse() {
                        s.thumb_width = v
                    }
                }
                "setting.window" => {
                    // let-chain：edition 2024 起是稳定语法（Rust 1.88+）
                    if let Some((w, h)) = value.split_once('x')
                        && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
                    {
                        s.window = (w, h);
                    }
                }
                _ => {
                    if let Some(rest) = key.strip_prefix("recent.") {
                        let _ = rest;
                        if let Some((path, page)) = value.rsplit_once('|')
                            && let Ok(p) = page.parse::<usize>()
                        {
                            self.recent.push(RecentEntry {
                                path: path.to_string(),
                                page: p,
                            });
                        }
                    } else if let Some(path) = key.strip_prefix("bookmark.") {
                        let pages: Vec<usize> = value
                            .split(',')
                            .filter_map(|v| v.trim().parse().ok())
                            .collect();
                        if !pages.is_empty() {
                            self.bookmarks.insert(path.to_string(), pages);
                        }
                    }
                }
            }
        }
    }

    pub fn touch_recent(&mut self, path: &str, page: usize) {
        self.recent.retain(|r| r.path != path);
        self.recent.insert(
            0,
            RecentEntry {
                path: path.to_string(),
                page,
            },
        );
        self.recent.truncate(20);
    }

    pub fn last_page(&self, path: &str) -> Option<usize> {
        self.recent.iter().find(|r| r.path == path).map(|r| r.page)
    }

    pub fn bookmarks_of(&self, path: &str) -> Vec<usize> {
        let mut v = self.bookmarks.get(path).cloned().unwrap_or_default();
        v.sort_unstable();
        v
    }

    pub fn toggle_bookmark(&mut self, path: &str, page: usize) -> bool {
        let list = self.bookmarks.entry(path.to_string()).or_default();
        if let Some(pos) = list.iter().position(|p| *p == page) {
            list.remove(pos);
            false
        } else {
            list.push(page);
            list.sort_unstable();
            true
        }
    }
}

/// 当前版本的配置文件路径。
fn config_file() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var("LOCALAPPDATA")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("USERPROFILE").ok().map(|p| {
                    let mut p = PathBuf::from(p);
                    p.push("AppData");
                    p.push("Local");
                    p
                })
            });
        if let Some(base) = base {
            return base.join("windComic").join("config.txt");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("windComic").join("config.txt");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("windComic")
            .join("config.txt");
    }
    PathBuf::from("windComic-config.txt")
}

/// 旧版本（comic-reader / 风阅 ComicReader）的配置文件路径。
/// 仅用于一次性迁移 —— 新版不再往这里写。
fn legacy_config_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(windows) {
        let base = std::env::var("LOCALAPPDATA")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("USERPROFILE").ok().map(|p| {
                    let mut p = PathBuf::from(p);
                    p.push("AppData");
                    p.push("Local");
                    p
                })
            });
        if let Some(base) = base {
            out.push(base.join("ComicReader").join("config.txt"));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        out.push(PathBuf::from(xdg).join("comic-reader").join("config.txt"));
    }
    if let Ok(home) = std::env::var("HOME") {
        out.push(
            PathBuf::from(home)
                .join(".config")
                .join("comic-reader")
                .join("config.txt"),
        );
    }
    out
}

/// 把旧目录里的配置搬到新目录。
///
/// 规则（与 windMusic 的 `migrate_from_legacy_dir` 一致）：
/// * **只在「新文件不存在、旧文件存在」时搬** —— 已有新配置就绝不覆盖；
/// * 用 `copy` 而不是 `rename` —— 跨卷会失败，且 rename 后源就没了
///   （违背「只迁移不删除」的承诺）。
fn migrate_legacy_config(new_file: &PathBuf) {
    if new_file.exists() {
        return;
    }
    for old in legacy_config_files() {
        if !old.is_file() {
            continue;
        }
        if let Some(dir) = new_file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::copy(&old, new_file) {
            Ok(_) => {}
            Err(e) => {
                // 拷贝失败要看得见：静默跳过等于让用户面对空配置。
                eprintln!("迁移旧配置失败（{} → {}）：{e}", old.display(), new_file.display());
            }
        }
        return;
    }
}

/// 把转换参数写成 `convert.xxx=值` 的文本行
fn convert_to_text(c: &ConvertConfig) -> String {
    let mut out = String::new();
    // 用宏而不是闭包：闭包会一直持有 `out` 的可变借用，后面就没法再 push_str 了
    macro_rules! opt {
        ($key:expr, $v:expr) => {
            if let Some(p) = $v {
                out.push_str(&format!("convert.{}={}\n", $key, p.to_string_lossy()));
            }
        };
    }
    opt!("temp_dir", &c.temp_dir);
    opt!("output_dir", &c.output_dir);
    out.push_str(&format!(
        "convert.image={}\n",
        match c.image {
            OutImage::Keep => "keep",
            OutImage::Jpeg => "jpg",
            OutImage::Png => "png",
        }
    ));
    out.push_str(&format!("convert.jpeg_quality={}\n", c.jpeg_quality));
    out.push_str(&format!(
        "convert.zip={}\n",
        match c.zip {
            ZipLevel::Store => "store",
            ZipLevel::Deflate => "deflate",
        }
    ));
    opt!("pdg_tool", &c.pdg_tool);
    if !c.pdg_args.is_empty() {
        out.push_str(&format!("convert.pdg_args={}\n", c.pdg_args));
    }
    opt!("djvu_tool", &c.djvu_tool);
    if !c.djvu_args.is_empty() {
        out.push_str(&format!("convert.djvu_args={}\n", c.djvu_args));
    }
    if c.keep_temp {
        out.push_str("convert.keep_temp=1\n");
    }
    out
}

impl Config {
    /// 只在测试里用：从指定文件加载配置（不碰用户真实配置文件）。
    #[cfg(test)]
    fn load_with_file(file: PathBuf) -> Self {
        let mut cfg = Self {
            settings: Settings::default(),
            recent: Vec::new(),
            bookmarks: HashMap::new(),
            convert: ConvertConfig::default(),
            file,
        };
        if let Ok(text) = std::fs::read_to_string(&cfg.file) {
            cfg.parse(&text);
        }
        cfg
    }
}

fn apply_convert(c: &mut ConvertConfig, key: &str, value: &str) {
    match key {
        "temp_dir" => c.temp_dir = opt_path(value),
        "output_dir" => c.output_dir = opt_path(value),
        "image" => {
            c.image = match value {
                "jpg" | "jpeg" => OutImage::Jpeg,
                "png" => OutImage::Png,
                _ => OutImage::Keep,
            }
        }
        "jpeg_quality" => {
            if let Ok(v) = value.parse() {
                c.jpeg_quality = v
            }
        }
        "zip" => {
            c.zip = match value {
                "deflate" => ZipLevel::Deflate,
                _ => ZipLevel::Store,
            }
        }
        "pdg_tool" => c.pdg_tool = opt_path(value),
        "pdg_args" => c.pdg_args = value.to_string(),
        "djvu_tool" => c.djvu_tool = opt_path(value),
        "djvu_args" => c.djvu_args = value.to_string(),
        "keep_temp" => c.keep_temp = value == "1",
        _ => {}
    }
}

fn opt_path(s: &str) -> Option<PathBuf> {
    if s.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 配置存取往返一致() {
        let dir = std::env::temp_dir().join("cr-config-test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("config.txt");
        let mut cfg = Config {
            settings: Settings::default(),
            recent: Vec::new(),
            bookmarks: HashMap::new(),
            convert: ConvertConfig::default(),
            file: file.clone(),
        };
        cfg.settings.view_mode = ViewMode::Double;
        cfg.settings.cache_mb = 256;
        cfg.touch_recent("D:/书/a.cbz", 12);
        cfg.toggle_bookmark("D:/书/a.cbz", 3);
        cfg.toggle_bookmark("D:/书/a.cbz", 88);
        cfg.save();

        let loaded = Config::load_with_file(file);
        assert_eq!(loaded.settings.view_mode, ViewMode::Double);
        assert_eq!(loaded.settings.cache_mb, 256);
        assert_eq!(loaded.last_page("D:/书/a.cbz"), Some(12));
        assert_eq!(loaded.bookmarks_of("D:/书/a.cbz"), vec![3, 88]);
    }

    #[test]
    fn 转换配置存取往返一致() {
        let dir = std::env::temp_dir().join("cr-config-conv-test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("config.txt");
        let mut cfg = Config {
            settings: Settings::default(),
            recent: Vec::new(),
            bookmarks: HashMap::new(),
            convert: ConvertConfig::default(),
            file: file.clone(),
        };
        cfg.convert.temp_dir = Some(PathBuf::from("D:/临时/转换"));
        cfg.convert.output_dir = Some(PathBuf::from("D:/漫画库"));
        cfg.convert.image = OutImage::Png;
        cfg.convert.jpeg_quality = 75;
        cfg.convert.zip = ZipLevel::Deflate;
        cfg.convert.djvu_tool = Some(PathBuf::from("C:/tools/ddjvu.exe"));
        cfg.convert.djvu_args = "-format=png -page={page}".to_string();
        cfg.convert.keep_temp = true;
        cfg.save();

        let loaded = Config::load_with_file(file);
        assert_eq!(loaded.convert.temp_dir.as_deref(), Some(std::path::Path::new("D:/临时/转换")));
        assert_eq!(loaded.convert.output_dir.as_deref(), Some(std::path::Path::new("D:/漫画库")));
        assert_eq!(loaded.convert.image, OutImage::Png);
        assert_eq!(loaded.convert.jpeg_quality, 75);
        assert_eq!(loaded.convert.zip, ZipLevel::Deflate);
        assert_eq!(loaded.convert.djvu_args, "-format=png -page={page}");
        assert!(loaded.convert.keep_temp);
        // 没写过的字段应保持默认
        assert_eq!(loaded.convert.pdg_tool, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
