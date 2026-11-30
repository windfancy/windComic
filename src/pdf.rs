//! PDF 支持：提取每页嵌入的图像（扫描本 / 图片排版 PDF）。
//!
//! 只依赖 lopdf（纯 Rust），不引入 pdfium / mupdf 等大型本地库，保证程序体积。
//! 支持 DCTDecode（JPEG，最常见）与 FlateDecode（含 PNG 预测器的原始像素）。

use std::path::Path;

use anyhow::{anyhow, Result};
use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::source::{file_stem, Book, BookMeta, RawPage};

pub struct PdfBook {
    meta: BookMeta,
    doc: Document,
    /// 每一页对应的图像 XObject 的 object id
    image_ids: Vec<Option<ObjectId>>,
}

impl PdfBook {
    pub fn open(path: &Path) -> Result<Self> {
        let doc = Document::load(path)?;
        if doc.is_encrypted() {
            return Err(anyhow!("暂不支持加密的 PDF"));
        }
        let pages = doc.get_pages();
        if pages.is_empty() {
            return Err(anyhow!("PDF 里没有找到页面"));
        }
        let mut image_ids = Vec::with_capacity(pages.len());
        let mut page_names = Vec::with_capacity(pages.len());
        for (no, page_id) in pages {
            image_ids.push(best_image_on_page(&doc, page_id));
            page_names.push(format!("第 {} 页", no));
        }
        Ok(Self {
            meta: BookMeta {
                title: file_stem(path),
                path: path.to_string_lossy().to_string(),
                page_names,
            },
            doc,
            image_ids,
        })
    }
}

impl Book for PdfBook {
    fn meta(&self) -> BookMeta {
        self.meta.clone()
    }
    fn page_count(&self) -> usize {
        self.image_ids.len()
    }
    fn read_page(&mut self, index: usize) -> Result<RawPage> {
        let id = self
            .image_ids
            .get(index)
            .ok_or_else(|| anyhow!("页码越界：{}", index))?
            .ok_or_else(|| anyhow!("该页没有找到图像数据（可能是纯文字/矢量 PDF）"))?;
        let obj = self.doc.get_object(id)?;
        let stream = obj
            .as_stream()
            .map_err(|_| anyhow!("页面图像对象不是数据流"))?;
        let filters = filter_names(&stream.dict);
        if filters.iter().any(|f| f == "DCTDecode") {
            // JPEG 字节流：单滤镜时原始内容就是 JPEG；否则先尝试解压
            let data = if filters.len() == 1 {
                stream.content.clone()
            } else {
                stream
                    .decompressed_content()
                    .unwrap_or_else(|_| stream.content.clone())
            };
            Ok(RawPage::Encoded(data))
        } else if filters.iter().any(|f| f == "FlateDecode") {
            let raw = stream.decompressed_content()?;
            decode_flate_image(&self.doc, &stream.dict, &raw)
        } else if filters.is_empty() {
            decode_flate_image(&self.doc, &stream.dict, &stream.content)
        } else {
            Err(anyhow!("暂不支持的 PDF 图像编码：{}", filters.join(" + ")))
        }
    }
}

// ---------------------------------------------------------------- 寻找页面主图

fn best_image_on_page(doc: &Document, page_id: ObjectId) -> Option<ObjectId> {
    let mut ids: Vec<ObjectId> = Vec::new();
    let mut node = page_id;
    for _ in 0..16 {
        let dict = doc.get_dictionary(node).ok()?;
        if let Some(xd) = resource_xobjects(doc, dict) {
            for (_, v) in xd.iter() {
                if let Ok(id) = v.as_reference() {
                    ids.push(id);
                }
            }
        }
        if !ids.is_empty() {
            break;
        }
        match dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok()) {
            Some(parent) => node = parent,
            None => break,
        }
    }
    let mut best: Option<(ObjectId, u64)> = None;
    for id in ids {
        let Ok(obj) = doc.get_object(id) else { continue };
        let Ok(stream) = obj.as_stream() else { continue };
        if stream.dict.get(b"Subtype").and_then(|o| o.as_name()).ok() != Some(b"Image") {
            continue;
        }
        if stream
            .dict
            .get(b"ImageMask")
            .and_then(|o| o.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let w = stream.dict.get(b"Width").and_then(|o| o.as_i64()).unwrap_or(0);
        let h = stream.dict.get(b"Height").and_then(|o| o.as_i64()).unwrap_or(0);
        let area = (w * h).max(0) as u64;
        if best.map(|(_, a)| area > a).unwrap_or(true) {
            best = Some((id, area));
        }
    }
    best.map(|(id, _)| id)
}

fn resource_xobjects<'a>(doc: &'a Document, dict: &'a Dictionary) -> Option<&'a Dictionary> {
    let res = dict.get(b"Resources").ok()?;
    let res_dict = match res {
        Object::Reference(r) => doc.get_dictionary(*r).ok()?,
        Object::Dictionary(d) => d,
        _ => return None,
    };
    match res_dict.get(b"XObject").ok()? {
        Object::Reference(r) => doc.get_dictionary(*r).ok(),
        Object::Dictionary(d) => Some(d),
        _ => None,
    }
}

// ---------------------------------------------------------------- 解码 Flate 图像

fn filter_names(dict: &Dictionary) -> Vec<String> {
    match dict.get(b"Filter") {
        Ok(Object::Name(n)) => vec![String::from_utf8_lossy(n).to_string()],
        Ok(Object::Array(arr)) => arr
            .iter()
            .filter_map(|o| o.as_name().ok())
            .map(|n| String::from_utf8_lossy(n).to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// 色彩空间的分量数，以及 Indexed 空间的调色板
struct ColorSpace {
    components: usize,
    palette: Option<Vec<u8>>,
}

fn color_space(doc: &Document, dict: &Dictionary) -> Result<ColorSpace> {
    let cs = match dict.get(b"ColorSpace") {
        Ok(Object::Name(n)) => match n.as_slice() {
            b"DeviceGray" | b"G" | b"Gray" => ColorSpace { components: 1, palette: None },
            b"DeviceRGB" | b"RGB" => ColorSpace { components: 3, palette: None },
            b"DeviceCMYK" | b"CMYK" => ColorSpace { components: 4, palette: None },
            _ => return Err(anyhow!("不支持的色彩空间：{}", String::from_utf8_lossy(n))),
        },
        Ok(Object::Array(arr)) => {
            let kind = arr.first().and_then(|o| o.as_name().ok()).unwrap_or_default();
            match kind {
                b"ICCBased" => {
                    let id = arr.get(1).and_then(|o| o.as_reference().ok());
                    let n = match id {
                        Some(id) => doc
                            .get_object(id)
                            .ok()
                            .and_then(|o| o.as_stream().ok())
                            .and_then(|s| s.dict.get(b"N").ok())
                            .and_then(|o| o.as_i64().ok())
                            .unwrap_or(3),
                        None => 3,
                    };
                    ColorSpace { components: n as usize, palette: None }
                }
                b"Indexed" | b"I" => {
                    let base_components = match arr.get(1) {
                        Some(Object::Name(n)) if n.as_slice() == b"DeviceRGB" => 3,
                        Some(Object::Name(n)) if n.as_slice() == b"DeviceCMYK" => 4,
                        _ => 1,
                    };
                    let palette = match arr.get(3) {
                        Some(Object::String(bytes, _)) => Some(bytes.clone()),
                        Some(Object::Reference(id)) => doc
                            .get_object(*id)
                            .ok()
                            .and_then(|o| o.as_stream().ok())
                            .map(|s| s.decompressed_content().unwrap_or_else(|_| s.content.clone())),
                        _ => None,
                    };
                    // Indexed 每个像素只有 1 个索引分量，调色板提供 base_components 个分量
                    let _ = base_components;
                    ColorSpace { components: 1, palette }
                }
                b"Separation" | b"DeviceN" => ColorSpace { components: 1, palette: None },
                _ => return Err(anyhow!("不支持的色彩空间数组：{}", String::from_utf8_lossy(kind))),
            }
        }
        _ => ColorSpace { components: 3, palette: None },
    };
    Ok(cs)
}

fn decode_flate_image(doc: &Document, dict: &Dictionary, raw: &[u8]) -> Result<RawPage> {
    let w = dict.get(b"Width").and_then(|o| o.as_i64()).unwrap_or(0) as u32;
    let h = dict.get(b"Height").and_then(|o| o.as_i64()).unwrap_or(0) as u32;
    if w == 0 || h == 0 {
        return Err(anyhow!("PDF 图像尺寸无效"));
    }
    let bpc = dict
        .get(b"BitsPerComponent")
        .and_then(|o| o.as_i64())
        .unwrap_or(8);
    if bpc != 8 {
        return Err(anyhow!("暂不支持 {} 位深的 PDF 图像（仅支持 8 位）", bpc));
    }
    let cs = color_space(doc, dict)?;
    let decode_parms: Option<Dictionary> = dict
        .get(b"DecodeParms")
        .or_else(|_| dict.get(b"DP"))
        .ok()
        .and_then(|o| match o {
            Object::Dictionary(d) => Some(d.clone()),
            Object::Array(a) => a.first().and_then(|o| o.as_dict().ok()).cloned(),
            _ => None,
        });
    let colors = decode_parms
        .as_ref()
        .and_then(|d| d.get(b"Colors").ok())
        .and_then(|o| o.as_i64().ok())
        .map(|c| c as usize)
        .unwrap_or(cs.components);
    let predictor = decode_parms
        .as_ref()
        .and_then(|d| d.get(b"Predictor").ok())
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(1);

    let cs_components = cs.components.max(1);
    let bpp = colors.max(1);
    let row_bytes = (w as usize * cs_components * 8).div_ceil(8);
    let needed = row_bytes * h as usize;
    let mut data = raw.to_vec();
    if data.len() < needed {
        return Err(anyhow!("PDF 图像数据不完整"));
    }
    data.truncate(needed);
    if predictor >= 10 {
        apply_png_predictor(&mut data, row_bytes, h as usize, bpp, predictor);
    }

    // 反相（/Decode [1 0]）
    let invert = match dict.get(b"Decode").ok().and_then(|o| o.as_array().ok()) {
        Some(arr) if arr.len() >= 2 => object_number(&arr[0]) == 1.0 && object_number(&arr[1]) == 0.0,
        _ => false,
    };

    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    let px_count = w as usize * h as usize;
    match cs_components {
        1 => {
            for i in 0..px_count {
                let v = data.get(i).copied().unwrap_or(0);
                let v = if invert { 255 - v } else { v };
                if let Some(pal) = &cs.palette {
                    let idx = v as usize * 3;
                    let r = pal.get(idx).copied().unwrap_or(0);
                    let g = pal.get(idx + 1).copied().unwrap_or(0);
                    let b = pal.get(idx + 2).copied().unwrap_or(0);
                    rgba.extend_from_slice(&[r, g, b, 255]);
                } else {
                    rgba.extend_from_slice(&[v, v, v, 255]);
                }
            }
        }
        3 => {
            for i in 0..px_count {
                let o = i * 3;
                let r = if invert { 255 - data[o] } else { data[o] };
                let g = if invert { 255 - data[o + 1] } else { data[o + 1] };
                let b = if invert { 255 - data[o + 2] } else { data[o + 2] };
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        4 => {
            for i in 0..px_count {
                let o = i * 4;
                let (r, g, b) = cmyk_to_rgb(data[o], data[o + 1], data[o + 2], data[o + 3]);
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        n => return Err(anyhow!("不支持的 PDF 色彩分量数：{}", n)),
    }
    Ok(RawPage::Rgba { w, h, data: rgba })
}

fn cmyk_to_rgb(c: u8, m: u8, y: u8, k: u8) -> (u8, u8, u8) {
    let (c, m, y, k) = (
        c as f32 / 255.0,
        m as f32 / 255.0,
        y as f32 / 255.0,
        k as f32 / 255.0,
    );
    let r = ((1.0 - c.min(1.0)) * (1.0 - k.min(1.0)) * 255.0) as u8;
    let g = ((1.0 - m.min(1.0)) * (1.0 - k.min(1.0)) * 255.0) as u8;
    let b = ((1.0 - y.min(1.0)) * (1.0 - k.min(1.0)) * 255.0) as u8;
    (r, g, b)
}

/// PNG 预测器还原（PDF 的 /Predictor 10–15）
fn apply_png_predictor(data: &mut Vec<u8>, row_bytes: usize, height: usize, bpp: usize, predictor: i64) {
    if predictor == 15 {
        // 每行首字节是滤波类型
        let stride = row_bytes + 1;
        if data.len() < stride * height {
            return;
        }
        let mut out = vec![0u8; row_bytes * height];
        let mut prev: Vec<u8> = vec![0u8; row_bytes];
        for y in 0..height {
            let src = &data[y * stride..(y + 1) * stride];
            let ft = src[0];
            let mut row = src[1..].to_vec();
            unfilter_row(&mut row, &prev, bpp, ft);
            out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(&row);
            prev = row;
        }
        *data = out;
    } else {
        let ft = (predictor - 10).clamp(0, 4) as u8;
        let mut prev: Vec<u8> = vec![0u8; row_bytes];
        for y in 0..height {
            let start = y * row_bytes;
            let mut row = data[start..start + row_bytes].to_vec();
            unfilter_row(&mut row, &prev, bpp, ft);
            data[start..start + row_bytes].copy_from_slice(&row);
            prev = row;
        }
    }
}

fn unfilter_row(cur: &mut [u8], prev: &[u8], bpp: usize, ft: u8) {
    for i in 0..cur.len() {
        let a = if i >= bpp { cur[i - bpp] } else { 0 };
        let b = prev.get(i).copied().unwrap_or(0);
        let c = if i >= bpp { prev.get(i - bpp).copied().unwrap_or(0) } else { 0 };
        let v = cur[i];
        cur[i] = match ft {
            0 => v,
            1 => v.wrapping_add(a),
            2 => v.wrapping_add(b),
            3 => v.wrapping_add(((a as u16 + b as u16) / 2) as u8),
            4 => v.wrapping_add(paeth(a, b, c)),
            _ => v,
        };
    }
}

fn object_number(o: &Object) -> f64 {
    match o {
        Object::Integer(i) => *i as f64,
        Object::Real(f) => *f as f64,
        _ => 0.0,
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let pa = (p - a as i16).abs();
    let pb = (p - b as i16).abs();
    let pc = (p - c as i16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 预测器还原正确() {
        // 2x2，RGB，使用 Sub(filter=1) 预测
        let row_bytes = 6;
        let mut data = vec![0u8; row_bytes * 2];
        // 原始像素：第一行 [10,20,30, 40,50,60]，第二行 [70,80,90, 100,110,120]
        data[0..3].copy_from_slice(&[10, 20, 30]);
        data[3..6].copy_from_slice(&[30, 30, 30]); // 差分 Sub
        data[6..9].copy_from_slice(&[70, 80, 90]);
        data[9..12].copy_from_slice(&[30, 30, 30]);
        apply_png_predictor(&mut data, row_bytes, 2, 3, 11);
        assert_eq!(&data[0..6], &[10, 20, 30, 40, 50, 60]);
        assert_eq!(&data[6..12], &[70, 80, 90, 100, 110, 120]);
    }

    #[test]
    fn flate图像加预测器还原为rgba() {
        use lopdf::{Dictionary as Dict, Object as Obj};
        let mut dict = Dict::new();
        dict.set("Width", Obj::Integer(4));
        dict.set("Height", Obj::Integer(2));
        dict.set("BitsPerComponent", Obj::Integer(8));
        dict.set("ColorSpace", Obj::Name(b"DeviceRGB".to_vec()));
        let mut dp = Dict::new();
        dp.set("Predictor", Obj::Integer(12)); // PNG Up
        dp.set("Columns", Obj::Integer(4));
        dp.set("Colors", Obj::Integer(3));
        dict.set("DecodeParms", Obj::Dictionary(dp));

        // 第一行原始像素，第二行存的是相对上一行的差值（全部 +1）
        let mut raw = vec![10u8, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        raw.extend_from_slice(&[1u8; 12]);
        let doc = Document::new();
        match decode_flate_image(&doc, &dict, &raw).unwrap() {
            RawPage::Rgba { w, h, data } => {
                assert_eq!((w, h), (4, 2));
                assert_eq!(&data[0..4], &[10, 20, 30, 255], "第一行第一个像素");
                assert_eq!(&data[12..16], &[100, 110, 120, 255], "第一行最后一个像素");
                assert_eq!(&data[16..20], &[11, 21, 31, 255], "第二行应为上一行 +1");
            }
            RawPage::Encoded(_) => panic!("Flate 图像应解码为 RGBA"),
        }
    }

    #[test]
    fn cmyk转换合理() {
        let (r, g, b) = cmyk_to_rgb(0, 0, 0, 0);
        assert_eq!((r, g, b), (255, 255, 255));
        let (r, g, b) = cmyk_to_rgb(0, 0, 0, 255);
        assert_eq!((r, g, b), (0, 0, 0));
    }
}
