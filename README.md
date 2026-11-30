# windComic

轻量本地漫画 / 画集 / CBZ 阅读器。Rust + egui 编写，单文件 exe，无联网、无运行时依赖、不写注册表。

## 特性

- **格式**：CBZ / ZIP、CB7 / 7Z、PDF（图像型）、MOBI、EPUB、CBR（需系统 `7z` 或 `unrar`）、图片文件夹、单张图片
- **秒开**：打开只读索引（ZIP 中央目录 / 7z 头 / PDF 页树），翻页才按页解码
- **翻页顺**：后台双通道预取 + 按字节计费的 LRU 缓存 + 按显示宽度下采样
- **阅读**：单页 / 双页（含日漫右→左）/ 连续滚动，缩放平移、缩略图栏、书签、夜间模式、全屏
- **格式转换**：PDF / EPUB / MOBI / PDG / DjVu → CBZ

## 构建

需要 Rust 1.85+（edition 2024）：

```bash
cargo build --release
```

产物为单个 `target/release/windComic.exe`，复制到任意目录即可运行。

## 运行

```bash
windComic.exe "D:\书\xxx.cbz"
```

## 文档

完整功能、快捷键、性能设计、已知限制与目录结构见 [功能说明书.md](功能说明书.md)。

## 许可证

[MIT](LICENSE) © 2025 windfancy
