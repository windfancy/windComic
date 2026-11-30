//! windComic 的库入口（供集成测试与命令行程序共用）

// 包名刻意用 camelCase（产物是 windComic.exe），rustc 会为此报
// `non_snake_case`。这不是代码命名问题，就地压掉以保持 clippy 零告警；
// 本 crate 内标识符仍全部遵循 snake_case 约定。
#![allow(non_snake_case)]

pub mod app;
pub mod appicon;
pub mod cache;
pub mod config;
pub mod convert;
pub mod convert_ui;
pub mod epub;
pub mod mobi;
pub mod pdf;
pub mod source;
