//! 이미지 처리: EXIF 방향 보정, 리사이징(긴 변 1,280px)·JPEG 압축(품질 80),
//! 썸네일 생성, EXIF 촬영시각 읽기, QR 판독(rqrr).
//! plan.md §2.2 용량 표준화, §3.2 1단계 EXIF 군집화, 3단계 QR 1차 스캔에 대응.

use crate::error::{CoreError, CoreResult};
use chrono::NaiveDateTime;
use image::{DynamicImage, ImageReader};
use std::io::Cursor;
use std::path::Path;

pub const MAX_LONG_EDGE: u32 = 1280;
pub const JPEG_QUALITY: u8 = 80;
pub const THUMB_LONG_EDGE: u32 = 320;

#[derive(Debug, Clone, Default)]
pub struct ExifInfo {
    pub captured_at: Option<NaiveDateTime>,
    /// EXIF orientation (1~8), 없으면 1
    pub orientation: u16,
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub image: DynamicImage,
    pub exif: ExifInfo,
}

/// 고해상도 이미지 내 물품 스티커(RFID/자산 라벨) 후보 영역.
#[derive(Debug, Clone)]
pub struct StickerRoi {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub area_ratio: f32,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct ProcessedImage {
    pub bytes: Vec<u8>,
    pub thumb_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub exif: ExifInfo,
}

/// EXIF orientation 값(1~8)에 따라 이미지를 보정한다.
pub fn apply_orientation(img: &DynamicImage, orientation: u16) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img.clone(),
    }
}

/// 파일에서 EXIF 촬영시각·방향을 읽는다 (실패 시 기본값).
pub fn read_exif(path: &Path) -> ExifInfo {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return ExifInfo { orientation: 1, ..Default::default() },
    };
    let mut bufreader = std::io::BufReader::new(file);
    match exif::Reader::new().read_from_container(&mut bufreader) {
        Ok(r) => parse_exif(&r),
        Err(_) => ExifInfo { orientation: 1, ..Default::default() },
    }
}

fn parse_exif(parsed: &exif::Exif) -> ExifInfo {
    let mut info = ExifInfo { orientation: 1, ..Default::default() };
    let mut dt_original: Option<NaiveDateTime> = None;
    let mut dt_digitized: Option<NaiveDateTime> = None;
    let mut dt_modify: Option<NaiveDateTime> = None;

    let field_dt = |field: &exif::Field| -> Option<NaiveDateTime> {
        // 원본 ASCII 값 사용: display_as()는 날짜 구분자를 '-'로 바꿔
        // EXIF 원표기("2026:12:11 09:30:00") 파싱이 실패할 수 있다.
        let text = match &field.value {
            exif::Value::Ascii(v) => v
                .first()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default(),
            _ => field
                .value
                .display_as(field.tag)
                .to_string()
                .trim_matches('"')
                .to_string(),
        };
        parse_exif_datetime(&text)
    };

    for field in parsed.fields() {
        match field.tag {
            exif::Tag::DateTimeOriginal => {
                if dt_original.is_none() {
                    dt_original = field_dt(field);
                }
            }
            exif::Tag::DateTimeDigitized => {
                if dt_digitized.is_none() {
                    dt_digitized = field_dt(field);
                }
            }
            exif::Tag::DateTime => {
                if dt_modify.is_none() {
                    dt_modify = field_dt(field);
                }
            }
            exif::Tag::Orientation => {
                if field.ifd_num == exif::In::PRIMARY {
                    if let Some(s) = field.value.get_uint(0) {
                        info.orientation = s as u16;
                    }
                }
            }
            _ => {}
        }
    }
    // EXIF 촬영 원본 시각(ExifIFD)을 IFD0 수정 시각(DateTime)보다 우선한다.
    info.captured_at = dt_original.or(dt_digitized).or(dt_modify);
    info
}

/// EXIF 날짜 문자열 파싱. 원표기는 "2026:12:11 09:30:00"이나
/// display_as() 경유 시 "2026-12-11 09:30:00"으로 바뀌므로 양쪽 모두 허용한다.
fn parse_exif_datetime(text: &str) -> Option<NaiveDateTime> {
    let t = text.trim().trim_end_matches('\0').trim_matches('"');
    NaiveDateTime::parse_from_str(t, "%Y:%m:%d %H:%M:%S")
        .ok()
        .or_else(|| NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").ok())
}

/// 메모리 폭탄(decompression bomb) 방지용 디코더 제한 (48MP~64MP 스마트폰 원본 지원).
fn image_limits() -> image::Limits {
    let mut lim = image::Limits::default();
    lim.max_image_width = Some(16_384);
    lim.max_image_height = Some(16_384);
    lim.max_alloc = Some(256 * 1024 * 1024);
    lim
}

/// 투명 배경(RGBA PNG 등)을 흰색으로 합성한 뒤 RGB8로 변환한다.
fn flatten_to_rgb8(img: &DynamicImage) -> image::RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = image::RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3] as u32;
        let inv = 255 - a;
        let r = ((px[0] as u32 * a + 255 * inv) / 255) as u8;
        let g = ((px[1] as u32 * a + 255 * inv) / 255) as u8;
        let b = ((px[2] as u32 * a + 255 * inv) / 255) as u8;
        out.put_pixel(x, y, image::Rgb([r, g, b]));
    }
    out
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> CoreResult<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    let rgb = flatten_to_rgb8(img);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode_image(&rgb)
        .map_err(|e| CoreError::Image(e.to_string()))?;
    Ok(out.into_inner())
}

/// 경로의 이미지를 EXIF 방향 보정까지 수행해 원본 해상도로 디코딩한다 (OCR/ROI 크롭용).
pub fn decode_oriented_file(path: &Path) -> CoreResult<DecodedImage> {
    let exif = read_exif(path);
    let mut reader = ImageReader::open(path)
        .map_err(|e| CoreError::Image(format!("이미지 열기 실패: {e}")))?
        .with_guessed_format()
        .map_err(|e| CoreError::Image(e.to_string()))?;
    reader.limits(image_limits());
    let decoded = reader
        .decode()
        .map_err(|e| CoreError::Image(format!("이미지 디코딩 실패: {e}")))?;
    let image = apply_orientation(&decoded, exif.orientation);
    Ok(DecodedImage { image, exif })
}

/// 바이트 배열을 EXIF 방향 보정까지 수행해 원본 해상도로 디코딩한다 (OCR/ROI 크롭용).
pub fn decode_oriented_bytes(bytes: &[u8]) -> CoreResult<DecodedImage> {
    let exif = read_exif_from_bytes(bytes);
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| CoreError::Image(e.to_string()))?;
    reader.limits(image_limits());
    let decoded = reader
        .decode()
        .map_err(|e| CoreError::Image(format!("이미지 디코딩 실패: {e}")))?;
    let image = apply_orientation(&decoded, exif.orientation);
    Ok(DecodedImage { image, exif })
}

/// 이미 디코딩·방향 보정된 이미지를 DB 저장용(긴 변 1,280px JPEG + 320px 썸네일)으로 압축한다.
pub fn encode_for_storage(img: &DynamicImage, exif: ExifInfo) -> CoreResult<ProcessedImage> {
    finish(img.clone(), exif)
}

/// 경로의 이미지를 읽어 방향 보정 + 리사이징 + JPEG 압축한다.
pub fn process_image_file(path: &Path) -> CoreResult<ProcessedImage> {
    let dec = decode_oriented_file(path)?;
    finish(dec.image, dec.exif)
}

/// 바이트 배열(업로드본)을 동일하게 처리한다. EXIF는 바이트에서 재파싱한다.
pub fn process_image_bytes(bytes: &[u8]) -> CoreResult<ProcessedImage> {
    let dec = decode_oriented_bytes(bytes)?;
    finish(dec.image, dec.exif)
}

fn read_exif_from_bytes(bytes: &[u8]) -> ExifInfo {
    let mut cur = Cursor::new(bytes);
    match exif::Reader::new().read_from_container(&mut cur) {
        Ok(r) => parse_exif(&r),
        Err(_) => ExifInfo { orientation: 1, ..Default::default() },
    }
}

fn finish(img: DynamicImage, exif: ExifInfo) -> CoreResult<ProcessedImage> {
    let (w, h) = (img.width().max(1), img.height().max(1));
    let resized = if w.max(h) > MAX_LONG_EDGE {
        img.resize(MAX_LONG_EDGE, MAX_LONG_EDGE, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let bytes = encode_jpeg(&resized, JPEG_QUALITY)?;
    let thumb_src = if resized.width().max(resized.height()) > THUMB_LONG_EDGE {
        resized.resize(THUMB_LONG_EDGE, THUMB_LONG_EDGE, image::imageops::FilterType::Triangle)
    } else {
        resized.clone()
    };
    let thumb_bytes = encode_jpeg(&thumb_src, 70)?;
    Ok(ProcessedImage {
        width: resized.width(),
        height: resized.height(),
        bytes,
        thumb_bytes,
        exif,
    })
}

/// 이미 디코딩된 고해상도 이미지에서 직접 QR 코드를 판독한다 (JPEG 재압축 손실 없음).
pub fn decode_qr_texts_from_image(img: &DynamicImage) -> Vec<String> {
    let gray = img.to_luma8();
    let (w, h) = (gray.width() as usize, gray.height() as usize);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| {
        gray.get_pixel(x as u32, y as u32)[0]
    });
    let mut out = Vec::new();
    for grid in prepared.detect_grids() {
        if let Ok((_meta, content)) = grid.decode() {
            let s = content.trim().to_string();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// QR 코드를 판독해 내용 문자열 목록을 반환한다 (rqrr, 순수 Rust).
/// 판독 실패는 빈 목록 (호출자는 OCR 폴백/수동 검수로 진행).
pub fn decode_qr_texts(bytes: &[u8]) -> Vec<String> {
    let img = match ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|mut r| {
            r.limits(image_limits());
            r.decode().ok()
        })
    {
        Some(i) => i,
        None => return Vec::new(),
    };
    decode_qr_texts_from_image(&img)
}

/// 두 ROI 박스의 IoU(겹침 비율)를 계산한다.
fn roi_iou(a: &StickerRoi, b: &StickerRoi) -> f32 {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }
    let inter = ((x1 - x0) as f64) * ((y1 - y0) as f64);
    let union = (a.w as f64 * a.h as f64) + (b.w as f64 * b.h as f64) - inter;
    if union <= 0.0 {
        0.0
    } else {
        (inter / union) as f32
    }
}

/// 전체 기기 사진 속에서 RFID/물품 스티커 후보 영역을 다중 조명·색상 조건으로 탐지한다.
/// - 어두운 본체·밝은 베이지 본체뿐 아니라 어두운 실내·그림자·따뜻한 조명·노란/금속 라벨에서도
///   스티커를 분리할 수 있도록 원색 다중 임계값 + 조명 정규화(Retinex) 프록시 임계값을 병행한다.
/// - 1픽셀 형태학적 팽창으로 내부 글자·표선 때문에 라벨이 조각나는 것을 방지하고,
///   상대적 어두운 잉크(지역 평균 대비)와 에지 밀도로 실제 스티커만 선별한다.
pub fn detect_sticker_rois(img: &DynamicImage, max_rois: usize) -> Vec<StickerRoi> {
    if max_rois == 0 {
        return Vec::new();
    }
    let (ow, oh) = (img.width(), img.height());
    if ow < 64 || oh < 64 {
        return Vec::new();
    }
    let proxy_edge = 640u32;
    let proxy = if ow.max(oh) > proxy_edge {
        img.resize(proxy_edge, proxy_edge, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    };
    let rgb = proxy.to_rgb8();
    let (pw, ph) = (rgb.width() as usize, rgb.height() as usize);
    let total_px = (pw * ph).max(1) as f32;

    let mut luma = vec![0u8; pw * ph];
    let mut chroma_map = vec![0u8; pw * ph];
    for y in 0..ph {
        for x in 0..pw {
            let p = rgb.get_pixel(x as u32, y as u32);
            let (r, g, b) = (p[0], p[1], p[2]);
            let l = ((77u32 * r as u32 + 150u32 * g as u32 + 29u32 * b as u32) >> 8) as u8;
            let cmax = r.max(g).max(b);
            let cmin = r.min(g).min(b);
            let idx = y * pw + x;
            luma[idx] = l;
            chroma_map[idx] = cmax - cmin;
        }
    }

    // 저조도·그림자·노란/금속 라벨 대응용 조명 정규화 프록시 휘도
    let norm_proxy = normalize_illumination(&proxy).to_rgb8();
    let mut norm_luma = vec![0u8; pw * ph];
    let mut norm_chroma = vec![0u8; pw * ph];
    for y in 0..ph {
        for x in 0..pw {
            let p = norm_proxy.get_pixel(x as u32, y as u32);
            let (r, g, b) = (p[0], p[1], p[2]);
            let idx = y * pw + x;
            norm_luma[idx] = ((77u32 * r as u32 + 150u32 * g as u32 + 29u32 * b as u32) >> 8) as u8;
            norm_chroma[idx] = r.max(g).max(b) - r.min(g).min(b);
        }
    }

    let mut cands: Vec<StickerRoi> = Vec::new();
    let mut visited = vec![false; pw * ph];
    let mut mask = vec![false; pw * ph];
    let mut bright = vec![false; pw * ph];
    let mut queue = std::collections::VecDeque::new();

    // (use_norm_proxy, luma_thresh, chroma_max)
    let sweeps: &[(bool, u8, u8)] = &[
        (false, 150, 44),
        (false, 185, 36),
        (false, 208, 30),
        // 어두운 환경·따뜻한 색온도·노란/은색 라벨 구제용 조명 정규화 스윕
        (true, 175, 68),
        (true, 205, 52),
    ];

    for &(use_norm, luma_thresh, chroma_max) in sweeps {
        let cur_luma = if use_norm { &norm_luma } else { &luma };
        let cur_chroma = if use_norm { &norm_chroma } else { &chroma_map };
        for i in 0..pw * ph {
            bright[i] = cur_luma[i] >= luma_thresh && cur_chroma[i] <= chroma_max;
        }
        // 1픽셀 형태학적 팽창(이웃 중 2픽셀 이상 밝음)으로 스티커 내부 글자/표선 조각화 방지
        for y in 0..ph {
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(ph - 1);
            for x in 0..pw {
                let idx = y * pw + x;
                if bright[idx] {
                    mask[idx] = true;
                    continue;
                }
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(pw - 1);
                let mut hit = 0u8;
                for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        if bright[ny * pw + nx] {
                            hit += 1;
                        }
                    }
                }
                mask[idx] = hit >= 2;
            }
        }

        visited.fill(false);
        for sy in 0..ph {
            for sx in 0..pw {
                let sidx = sy * pw + sx;
                if !mask[sidx] || visited[sidx] {
                    continue;
                }
                visited[sidx] = true;
                queue.clear();
                queue.push_back((sx, sy));
                let (mut min_x, mut max_x, mut min_y, mut max_y) = (sx, sx, sy, sy);
                let mut area = 0usize;
                while let Some((x, y)) = queue.pop_front() {
                    area += 1;
                    if x < min_x { min_x = x; }
                    if x > max_x { max_x = x; }
                    if y < min_y { min_y = y; }
                    if y > max_y { max_y = y; }
                    let neighbors = [
                        (x.wrapping_sub(1), y),
                        (x + 1, y),
                        (x, y.wrapping_sub(1)),
                        (x, y + 1),
                    ];
                    for (nx, ny) in neighbors {
                        if nx < pw && ny < ph {
                            let nidx = ny * pw + nx;
                            if mask[nidx] && !visited[nidx] {
                                visited[nidx] = true;
                                queue.push_back((nx, ny));
                            }
                        }
                    }
                }

                let bw = (max_x - min_x + 1) as f32;
                let bh = (max_y - min_y + 1) as f32;
                let bbox_area = bw * bh;
                let area_ratio = bbox_area / total_px;
                if !(0.002..=0.60).contains(&area_ratio) {
                    continue;
                }
                let solidity = area as f32 / bbox_area.max(1.0);
                if solidity < 0.42 {
                    continue;
                }
                let aspect = bw / bh.max(1.0);
                if !(0.12..=8.0).contains(&aspect) {
                    continue;
                }

                // 영역 평균 휘도를 먼저 계산해 과노출/저조도 스티커 모두에서 상대적 잉크를 감지한다.
                let mut sum_l = 0u64;
                let mut sampled = 0usize;
                for y in min_y..max_y {
                    for x in min_x..max_x {
                        sum_l += cur_luma[y * pw + x] as u64;
                        sampled += 1;
                    }
                }
                if sampled < 36 {
                    continue;
                }
                let mean_l = (sum_l / sampled as u64) as i32;
                let ink_thresh = (mean_l - 24).min(155).max(30);

                let mut strong_edges = 0usize;
                let mut dark_ink = 0usize;
                for y in min_y..max_y {
                    for x in min_x..max_x {
                        let idx = y * pw + x;
                        let c = cur_luma[idx] as i32;
                        let dx = (c - cur_luma[idx + 1] as i32).abs();
                        let dy = (c - cur_luma[(y + 1) * pw + x] as i32).abs();
                        if dx >= 20 || dy >= 20 {
                            strong_edges += 1;
                        }
                        if c < ink_thresh {
                            dark_ink += 1;
                        }
                    }
                }
                let edge_density = strong_edges as f32 / sampled as f32;
                let ink_ratio = dark_ink as f32 / sampled as f32;
                if edge_density < 0.032 || ink_ratio < 0.012 {
                    continue;
                }

                let long_ratio = aspect.max(1.0 / aspect);
                let shape_bonus = if (1.8..=5.5).contains(&long_ratio) {
                    1.5
                } else {
                    0.85
                };
                let touches_border =
                    min_x == 0 || min_y == 0 || max_x + 1 >= pw || max_y + 1 >= ph;
                let border_penalty = if touches_border && area_ratio > 0.12 {
                    0.3
                } else {
                    1.0
                };
                let norm_penalty = if use_norm { 0.92 } else { 1.0 };
                let score = (edge_density * 2.5 + ink_ratio.min(0.45))
                    * solidity
                    * shape_bonus
                    * border_penalty
                    * norm_penalty;

                let sx_f = ow as f32 / pw as f32;
                let sy_f = oh as f32 / ph as f32;
                let pad_x = (bw * 0.20).max(8.0);
                let pad_y = (bh * 0.20).max(8.0);
                let ox0 = ((min_x as f32 - pad_x).max(0.0) * sx_f) as u32;
                let oy0 = ((min_y as f32 - pad_y).max(0.0) * sy_f) as u32;
                let ox1 = (((max_x as f32 + 1.0 + pad_x).min(pw as f32)) * sx_f).min(ow as f32) as u32;
                let oy1 = (((max_y as f32 + 1.0 + pad_y).min(ph as f32)) * sy_f).min(oh as f32) as u32;
                if ox1 > ox0 + 24 && oy1 > oy0 + 24 {
                    cands.push(StickerRoi {
                        x: ox0,
                        y: oy0,
                        w: ox1 - ox0,
                        h: oy1 - oy0,
                        area_ratio,
                        score,
                    });
                }
            }
        }
    }

    cands.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    let mut deduped: Vec<StickerRoi> = Vec::new();
    for cand in cands {
        if deduped.iter().all(|kept| roi_iou(kept, &cand) < 0.55) {
            deduped.push(cand);
            if deduped.len() >= max_rois {
                break;
            }
        }
    }
    deduped
}

/// 원본 고해상도 이미지에서 스티커 ROI를 잘라 CatmullRom 보간으로 640px+ 확대한다 (화질 왜곡 없는 원색 크롭).
pub fn crop_roi_plain(img: &DynamicImage, roi: &StickerRoi) -> DynamicImage {
    let cropped = img.crop_imm(roi.x, roi.y, roi.w, roi.h);
    let (w, h) = (cropped.width().max(1), cropped.height().max(1));
    let short_edge = w.min(h);
    let long_edge = w.max(h);
    if short_edge < 640 && long_edge < 1920 {
        let scale = (640.0 / short_edge as f32).min(1920.0 / long_edge as f32);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        cropped.resize_exact(nw, nh, image::imageops::FilterType::CatmullRom)
    } else if long_edge > 1920 {
        cropped.resize(1920, 1920, image::imageops::FilterType::Triangle)
    } else {
        cropped
    }
}

/// 원본 고해상도 이미지에서 스티커 ROI를 잘라 OCR에 최적인 크기·선명도로 준비한다.
/// 작은 스티커는 짧은 변 640px 이상(최대 긴 변 1920px)으로 CatmullRom 보간 확대하고,
/// 신경망 OCR(PP-OCRv5)에 최적화된 국소 대비 보정(CLAHE) + 약한 언샤프 마스킹을 적용한다.
pub fn crop_roi_for_ocr(img: &DynamicImage, roi: &StickerRoi) -> DynamicImage {
    let resized = crop_roi_plain(img, roi);
    enhance_for_ocr(&resized)
}

/// 휘도(Luma) 채널에 CLAHE(Contrast Limited Adaptive Histogram Equalization)를 적용한다.
/// 금속/은색 라벨의 정반사 핫스팟과 그늘진 저대비 글자를 동시에 보정하며,
/// 현대 신경망 OCR(PP-OCRv5)에 유리한 연속 계조(continuous-tone)를 유지한다.
pub fn apply_clahe_luma(img: &DynamicImage, tiles_x: usize, tiles_y: usize, clip_limit: f32) -> DynamicImage {
    let rgb = flatten_to_rgb8(img);
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    if w < 32 || h < 32 {
        return DynamicImage::ImageRgb8(rgb);
    }
    // 타일이 너무 작으면(avg≈1) 히스토그램 클리핑이 전체 신호를 평탄화하므로
    // 타일 한 변이 최소 ~64px 이상이 되도록 해상도에 맞춰 타일 수를 자동 조정한다.
    let tx = (w / 64).clamp(2, tiles_x.clamp(2, 16));
    let ty = (h / 64).clamp(2, tiles_y.clamp(2, 16));

    let mut luma = vec![0u8; w * h];
    for (idx, p) in rgb.pixels().enumerate() {
        luma[idx] = ((77u32 * p[0] as u32 + 150u32 * p[1] as u32 + 29u32 * p[2] as u32) >> 8) as u8;
    }

    // 타일별 클리핑 히스토그램 -> CDF LUT 구축
    let mut luts = vec![[0u8; 256]; tx * ty];
    for gy in 0..ty {
        let y0 = gy * h / ty;
        let y1 = ((gy + 1) * h / ty).max(y0 + 1).min(h);
        for gx in 0..tx {
            let x0 = gx * w / tx;
            let x1 = ((gx + 1) * w / tx).max(x0 + 1).min(w);
            let mut hist = [0u32; 256];
            let mut count = 0u32;
            for y in y0..y1 {
                let row = y * w;
                for x in x0..x1 {
                    hist[luma[row + x] as usize] += 1;
                    count += 1;
                }
            }
            if count == 0 {
                for i in 0..256 {
                    luts[gy * tx + gx][i] = i as u8;
                }
                continue;
            }
            let avg = (count as f32 / 256.0).max(1.0);
            let limit = (avg * clip_limit.max(1.0)).round().max(1.0) as u32;
            let mut excess = 0u32;
            for bin in &mut hist {
                if *bin > limit {
                    excess += *bin - limit;
                    *bin = limit;
                }
            }
            let redist = excess / 256;
            let rem = (excess % 256) as usize;
            for (i, bin) in hist.iter_mut().enumerate() {
                *bin += redist + u32::from(i < rem);
            }
            let mut cdf = 0u32;
            let mut cdf_min = None;
            let lut = &mut luts[gy * tx + gx];
            for (i, &c) in hist.iter().enumerate() {
                cdf += c;
                if cdf > 0 && cdf_min.is_none() {
                    cdf_min = Some(cdf);
                }
                let cmin = cdf_min.unwrap_or(0);
                let denom = count.saturating_sub(cmin).max(1);
                let mapped = ((cdf.saturating_sub(cmin) as f32 / denom as f32) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                lut[i] = mapped;
            }
        }
    }

    // 타일 중심 간 이중선형 보간으로 경계 단차 없이 휘도 매핑
    let tile_w = w as f32 / tx as f32;
    let tile_h = h as f32 / ty as f32;
    let mut out = image::RgbImage::new(w as u32, h as u32);
    for y in 0..h {
        let fy = ((y as f32 + 0.5) / tile_h) - 0.5;
        let gy0 = (fy.floor() as isize).clamp(0, ty as isize - 1) as usize;
        let gy1 = (gy0 + 1).min(ty - 1);
        let wy = if gy0 == gy1 { 0.0 } else { (fy - gy0 as f32).clamp(0.0, 1.0) };
        let row = y * w;
        for x in 0..w {
            let fx = ((x as f32 + 0.5) / tile_w) - 0.5;
            let gx0 = (fx.floor() as isize).clamp(0, tx as isize - 1) as usize;
            let gx1 = (gx0 + 1).min(tx - 1);
            let wx = if gx0 == gx1 { 0.0 } else { (fx - gx0 as f32).clamp(0.0, 1.0) };

            let l = luma[row + x] as usize;
            let v00 = luts[gy0 * tx + gx0][l] as f32;
            let v10 = luts[gy0 * tx + gx1][l] as f32;
            let v01 = luts[gy1 * tx + gx0][l] as f32;
            let v11 = luts[gy1 * tx + gx1][l] as f32;
            let top = v00 + (v10 - v00) * wx;
            let bot = v01 + (v11 - v01) * wx;
            let new_l = (top + (bot - top) * wy).clamp(0.0, 255.0);

            let p = rgb.get_pixel(x as u32, y as u32);
            let old_l = l as f32;
            let delta = new_l - old_l;
            let r = (p[0] as f32 + delta).clamp(0.0, 255.0) as u8;
            let g = (p[1] as f32 + delta).clamp(0.0, 255.0) as u8;
            let b = (p[2] as f32 + delta).clamp(0.0, 255.0) as u8;
            out.put_pixel(x as u32, y as u32, image::Rgb([r, g, b]));
        }
    }
    DynamicImage::ImageRgb8(out)
}

/// 빠른 분리형 3×3 가우시안 기반 언샤프 마스킹으로 흐린 글자 획의 경계를 복원한다.
/// `threshold` 미만의 미세 변화는 건드리지 않아 평탄한 배경의 노이즈 증폭을 막는다.
pub fn unsharp_mask(img: &DynamicImage, amount: f32, threshold: i32) -> DynamicImage {
    let rgb = flatten_to_rgb8(img);
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    if w < 3 || h < 3 || amount <= 0.0 {
        return DynamicImage::ImageRgb8(rgb);
    }
    let src = rgb.as_raw();
    // 수평 [1, 2, 1] / 4 블러
    let mut horiz = vec![0u8; src.len()];
    for y in 0..h {
        let row = y * w * 3;
        for x in 0..w {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(w - 1);
            let i0 = row + xm * 3;
            let i1 = row + x * 3;
            let i2 = row + xp * 3;
            for c in 0..3 {
                horiz[i1 + c] =
                    ((src[i0 + c] as u16 + (src[i1 + c] as u16) * 2 + src[i2 + c] as u16 + 2) >> 2)
                        as u8;
            }
        }
    }
    // 수직 [1, 2, 1] / 4 블러 + 언샤프 합성
    let mut out = vec![0u8; src.len()];
    for y in 0..h {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(h - 1);
        for x in 0..w {
            let i0 = (ym * w + x) * 3;
            let i1 = (y * w + x) * 3;
            let i2 = (yp * w + x) * 3;
            for c in 0..3 {
                let blurred = ((horiz[i0 + c] as u16
                    + (horiz[i1 + c] as u16) * 2
                    + horiz[i2 + c] as u16
                    + 2)
                    >> 2) as i32;
                let orig = src[i1 + c] as i32;
                let diff = orig - blurred;
                out[i1 + c] = if diff.abs() >= threshold {
                    (orig as f32 + diff as f32 * amount).round().clamp(0.0, 255.0) as u8
                } else {
                    src[i1 + c]
                };
            }
        }
    }
    DynamicImage::ImageRgb8(image::RgbImage::from_raw(w as u32, h as u32, out).unwrap_or(rgb))
}

/// 사진의 조명·대비·선명도 상태를 분석한 요약 정보 (다조건 적응형 OCR 전처리 선택용).
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageCondition {
    pub mean_luma: f32,
    pub std_luma: f32,
    pub highlight_ratio: f32,
    pub shadow_ratio: f32,
    pub uneven_range: f32,
    pub sharpness: f32,
}

impl ImageCondition {
    pub fn is_dark(&self) -> bool {
        self.mean_luma < 92.0 || self.shadow_ratio > 0.42
    }
    pub fn is_overexposed(&self) -> bool {
        self.mean_luma > 212.0 || self.highlight_ratio > 0.28
    }
    pub fn is_low_contrast(&self) -> bool {
        self.std_luma < 34.0
    }
    pub fn is_uneven(&self) -> bool {
        self.uneven_range > 62.0
    }
    pub fn is_blurry(&self) -> bool {
        self.sharpness < 14.0
    }
    pub fn is_challenging(&self) -> bool {
        self.is_dark()
            || self.is_overexposed()
            || self.is_low_contrast()
            || self.is_uneven()
            || self.is_blurry()
    }
}

/// 320px 프록시에서 밝기·대비·역광/그림자 편차·흐림(라플라시안 에지 강도)을 빠르게 진단한다.
pub fn analyze_image_condition(img: &DynamicImage) -> ImageCondition {
    let small = if img.width().max(img.height()) > 320 {
        img.resize(320, 320, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    };
    let gray = small.to_luma8();
    let (w, h) = (gray.width() as usize, gray.height() as usize);
    let n = (w * h).max(1);
    let raw = gray.as_raw();

    let mut sum = 0f64;
    let mut sum_sq = 0f64;
    let mut hi = 0usize;
    let mut lo = 0usize;
    // 4x4 격자 평균 밝기로 그림자/정반사 불균일도 측정
    let mut grid_sum = [0u64; 16];
    let mut grid_cnt = [0u64; 16];
    for y in 0..h {
        let gy = (y * 4 / h.max(1)).min(3);
        let row = y * w;
        for x in 0..w {
            let v = raw[row + x];
            let vf = v as f64;
            sum += vf;
            sum_sq += vf * vf;
            if v >= 242 {
                hi += 1;
            } else if v <= 48 {
                lo += 1;
            }
            let gx = (x * 4 / w.max(1)).min(3);
            let gi = gy * 4 + gx;
            grid_sum[gi] += v as u64;
            grid_cnt[gi] += 1;
        }
    }
    let mean = (sum / n as f64) as f32;
    let var = (sum_sq / n as f64 - (mean as f64) * (mean as f64)).max(0.0);
    let std_luma = var.sqrt() as f32;

    let mut min_g = 255.0f32;
    let mut max_g = 0.0f32;
    for i in 0..16 {
        if grid_cnt[i] > 0 {
            let m = grid_sum[i] as f32 / grid_cnt[i] as f32;
            min_g = min_g.min(m);
            max_g = max_g.max(m);
        }
    }

    // 3x3 라플라시안 절대평균으로 초점 흐림(blur) 정도 추정
    let mut lap_sum = 0u64;
    let mut lap_cnt = 0u64;
    if w >= 3 && h >= 3 {
        for y in 1..h - 1 {
            let row = y * w;
            for x in 1..w - 1 {
                let c = raw[row + x] as i32;
                let lap = (4 * c
                    - raw[row + x - 1] as i32
                    - raw[row + x + 1] as i32
                    - raw[(y - 1) * w + x] as i32
                    - raw[(y + 1) * w + x] as i32)
                    .abs();
                lap_sum += lap as u64;
                lap_cnt += 1;
            }
        }
    }
    let sharpness = if lap_cnt > 0 {
        lap_sum as f32 / lap_cnt as f32
    } else {
        20.0
    };

    ImageCondition {
        mean_luma: mean,
        std_luma,
        highlight_ratio: hi as f32 / n as f32,
        shadow_ratio: lo as f32 / n as f32,
        uneven_range: (max_g - min_g).max(0.0),
        sharpness,
    }
}

/// 저조도(어두움) 또는 과노출 사진의 계조를 LUT 감마 보정으로 자동 정규화한다.
pub fn apply_auto_gamma(img: &DynamicImage, mean_luma: f32) -> DynamicImage {
    let clamped = mean_luma.clamp(12.0, 245.0) / 255.0;
    let target = 0.56f32;
    let gamma = (target.ln() / clamped.ln()).clamp(0.42, 1.85);
    if (gamma - 1.0).abs() < 0.08 {
        return img.clone();
    }
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let f = (i as f32 / 255.0).powf(gamma) * 255.0;
        *slot = f.round().clamp(0.0, 255.0) as u8;
    }
    let mut rgb = flatten_to_rgb8(img);
    for p in rgb.pixels_mut() {
        p[0] = lut[p[0] as usize];
        p[1] = lut[p[1] as usize];
        p[2] = lut[p[2] as usize];
    }
    DynamicImage::ImageRgb8(rgb)
}

/// 조명 불균일(형광등 정반사·플래시 반사·부분 그림자)을 제거하는 Retinex 배경 나눗셈 정규화.
/// 저해상도 부드러운 배경 조명장을 추정한 뒤 원 휘도를 나누어 반사/그림자 구간 글자를 복원한다.
pub fn normalize_illumination(img: &DynamicImage) -> DynamicImage {
    let rgb = flatten_to_rgb8(img);
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    if w < 16 || h < 16 {
        return DynamicImage::ImageRgb8(rgb);
    }
    let small_w = (w / 16).clamp(12, 64) as u32;
    let small_h = (h / 16).clamp(12, 64) as u32;
    let gray = DynamicImage::ImageRgb8(rgb.clone()).to_luma8();
    let mut bg = image::imageops::resize(&gray, small_w, small_h, image::imageops::FilterType::Triangle);
    // 2회 3x3 박스 블러로 글자 획을 녹이고 순수 조명 변화만 남긴다.
    let (bw, bh) = (bg.width() as usize, bg.height() as usize);
    let mut tmp = vec![0u8; bw * bh];
    for _ in 0..2 {
        let src = bg.as_raw();
        for y in 0..bh {
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(bh - 1);
            for x in 0..bw {
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(bw - 1);
                let mut acc = 0u32;
                let mut cnt = 0u32;
                for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        acc += src[ny * bw + nx] as u32;
                        cnt += 1;
                    }
                }
                tmp[y * bw + x] = (acc / cnt.max(1)) as u8;
            }
        }
        bg = image::GrayImage::from_raw(bw as u32, bh as u32, tmp.clone()).unwrap_or(bg);
    }
    let illum = image::imageops::resize(&bg, w as u32, h as u32, image::imageops::FilterType::Triangle);
    let mut out = image::RgbImage::new(w as u32, h as u32);
    for y in 0..h {
        for x in 0..w {
            let p = rgb.get_pixel(x as u32, y as u32);
            let old_l = ((77u32 * p[0] as u32 + 150u32 * p[1] as u32 + 29u32 * p[2] as u32) >> 8) as f32;
            let bg_l = (illum.get_pixel(x as u32, y as u32)[0] as f32).max(28.0);
            let new_l = (old_l / bg_l * 212.0).clamp(0.0, 255.0);
            let delta = new_l - old_l;
            out.put_pixel(
                x as u32,
                y as u32,
                image::Rgb([
                    (p[0] as f32 + delta).clamp(0.0, 255.0) as u8,
                    (p[1] as f32 + delta).clamp(0.0, 255.0) as u8,
                    (p[2] as f32 + delta).clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }
    DynamicImage::ImageRgb8(out)
}

/// 신경망 OCR(PP-OCRv5)용 다조건 적응형 화질 보정:
/// 저조도/과노출 자동 감마 → 반사광/그림자 조명 정규화 → CLAHE 국소 대비 → 흐림 맞춤 언샤프 마스킹.
pub fn enhance_for_ocr(img: &DynamicImage) -> DynamicImage {
    let cond = analyze_image_condition(img);
    let mut cur = if cond.is_dark() || cond.is_overexposed() {
        apply_auto_gamma(img, cond.mean_luma)
    } else {
        img.clone()
    };
    if cond.is_uneven() {
        cur = normalize_illumination(&cur);
    }
    let clip = if cond.is_low_contrast() { 2.5 } else { 2.0 };
    let clahe = apply_clahe_luma(&cur, 8, 8, clip);
    let (amount, thresh) = if cond.is_blurry() { (0.62, 3) } else { (0.38, 4) };
    unsharp_mask(&clahe, amount, thresh)
}

/// 강한 정반사·그림자·흐림 구제용 조명 평탄화 + 고대비 보정 뷰 (2차/구제 패스용).
pub fn enhance_glare_shadow(img: &DynamicImage) -> DynamicImage {
    let flat = normalize_illumination(img);
    let clahe = apply_clahe_luma(&flat, 8, 8, 2.6);
    unsharp_mask(&clahe, 0.50, 3)
}

/// 한국 조달청/학교 RFID 스티커 특유의 파란 대각선 "RFID" 보안 워터마크 포함 여부를 판별한다.
/// 파란 벽/책상 오탐을 막기 위해 흰색/밝은 배경 비율과 스티커형 시안-블루 범위를 함께 확인한다.
pub fn has_blue_rfid_watermark(img: &DynamicImage) -> bool {
    let small = if img.width().max(img.height()) > 320 {
        img.resize(320, 320, image::imageops::FilterType::Nearest)
    } else {
        img.clone()
    };
    let rgb = flatten_to_rgb8(&small);
    let total = (rgb.width() * rgb.height()).max(1) as usize;
    let mut blue_wm = 0usize;
    let mut light_bg = 0usize;
    for p in rgb.pixels() {
        let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
        if b >= 135 && r >= 70 && g >= 95 && b - r >= 18 && b - g >= 6 {
            blue_wm += 1;
        }
        if r >= 150 && g >= 150 && b >= 150 {
            light_bg += 1;
        }
    }
    // 파란 워터마크가 1.2%~55% 범위이고 밝은 스티커 배경이 20% 이상일 때만 활성
    blue_wm * 1000 >= total * 12
        && blue_wm * 100 <= total * 55
        && light_bg * 100 >= total * 20
}

/// 파란색 RFID 워터마크를 광학적으로 제거한 고대비 OCR 이미지를 생성한다.
/// 1) HSV 채도 기반 파란/시안 잉크 픽셀 검출 → 로컬 흰 종이 밝기로 들어올려 워터마크 제거
/// 2) 블루 채널(B) 기반 투영과 결합해 겹친 검은 글자 획은 선명하게 보존
/// 3) 가로/세로 전체의 38% 이상 연속된 얇은 표 테두리선만 안전하게 완화 (한글 획·하이픈 보존)
pub fn dewatermark_blue_rfid(img: &DynamicImage) -> DynamicImage {
    let rgb = flatten_to_rgb8(img);
    let (w, h) = rgb.dimensions();
    let total = (w * h) as u32;
    if total < 64 {
        return DynamicImage::ImageRgb8(rgb);
    }
    // 1) HSV 채도 기반 블루/시안 워터마크 완화 + 블루 채널 히스토그램 산출
    let mut b_plane = vec![0u8; (w * h) as usize];
    let mut hist = [0u32; 256];
    // 밝은 배경 추정값 (상위 밝기 백분위 대체용 단순 샘플 평균)
    let mut bg_sum = 0u64;
    let mut bg_cnt = 0u64;
    for p in rgb.pixels() {
        let max_c = p[0].max(p[1]).max(p[2]);
        let min_c = p[0].min(p[1]).min(p[2]);
        if max_c >= 165 && max_c.saturating_sub(min_c) <= 26 {
            bg_sum += max_c as u64;
            bg_cnt += 1;
        }
    }
    let paper_luma = if bg_cnt > 20 {
        (bg_sum / bg_cnt).clamp(185, 248) as u8
    } else {
        232u8
    };

    for (idx, p) in rgb.pixels().enumerate() {
        let (r, g, b) = (p[0], p[1], p[2]);
        let rf = r as i32;
        let gf = g as i32;
        let bf = b as i32;
        let max_c = rf.max(gf).max(bf);
        let min_c = rf.min(gf).min(bf);
        let chroma = max_c - min_c;
        // 파란색/시안색 워터마크 픽셀 판별: B가 R/G보다 뚜렷하게 크고 일정 채도 이상인 경우
        let is_blue_wm = bf >= 115 && bf - rf >= 16 && bf - gf >= 5 && chroma >= 20;
        let val = if is_blue_wm {
            // 겹친 검은 글자(R·G가 매우 낮음)는 어둡게 유지하고, 순수 파란 잉크는 종이색으로 복원
            let rg_avg = (rf + gf) / 2;
            if rg_avg < 65 && bf < 165 {
                // 검은 글자 위를 지나가는 반투명 파란 워터마크 → 어두운 잉크 유지
                (rg_avg + 12).clamp(0, 255) as u8
            } else {
                // 블루 채널과 종이 밝기를 블렌딩해 워터마크를 깨끗이 지움
                let lifted = (bf as f32 * 0.65 + paper_luma as f32 * 0.35).round() as i32;
                lifted.clamp(0, 255) as u8
            }
        } else {
            // 일반 무채색 픽셀은 블루 채널(파란 잉크 반사 채널) 사용
            b
        };
        b_plane[idx] = val;
        hist[val as usize] += 1;
    }

    let low_cut = (total / 100).max(1);
    let high_cut = total.saturating_sub(low_cut);
    let mut acc = 0u32;
    let mut lo = 0u8;
    let mut hi = 255u8;
    for (i, &c) in hist.iter().enumerate() {
        acc += c;
        if acc >= low_cut {
            lo = i as u8;
            break;
        }
    }
    acc = 0;
    for (i, &c) in hist.iter().enumerate() {
        acc += c;
        if acc >= high_cut {
            hi = i as u8;
            break;
        }
    }
    let span = (hi.saturating_sub(lo)).max(1) as f32;
    for v in &mut b_plane {
        if hi > lo.saturating_add(16) {
            *v = ((*v).saturating_sub(lo) as f32 / span * 255.0).clamp(0.0, 255.0) as u8;
        }
    }

    // 2) 긴 직선 표 테두리 억제 (가로 폭 >= 42% 또는 세로 높이 >= 42% 연속 검은선만 백색화)
    suppress_long_grid_lines(&mut b_plane, w as usize, h as usize);

    let mut out = image::RgbImage::new(w, h);
    for (idx, dst) in out.pixels_mut().enumerate() {
        let v = b_plane[idx];
        *dst = image::Rgb([v, v, v]);
    }
    // 부드러운 CLAHE만 적용해 반사광/스크래치 구간의 대비를 균일화한다.
    let gray_rgb = DynamicImage::ImageRgb8(out);
    apply_clahe_luma(&gray_rgb, 8, 8, 1.5)
}

/// 표의 긴 직선 구분선(가로 폭 >= 42% 또는 세로 높이 >= 42% 연속 어두운 픽셀)만 억제한다.
/// 한글 획('ㅡ','ㅣ')이나 하이픈('-')처럼 짧은 선분은 절대 건드리지 않는다.
fn suppress_long_grid_lines(gray: &mut [u8], w: usize, h: usize) {
    if w < 80 || h < 40 {
        return;
    }
    let dark_th = 115u8;
    let h_min_run = (w * 42) / 100;
    let v_min_run = (h * 42) / 100;
    let mut to_clear: Vec<usize> = Vec::new();

    // 가로 긴 선 탐지 (두께 1~3px 얇은 선만, 굵은 검은 띠 제외)
    for y in 1..h.saturating_sub(1) {
        let row = y * w;
        let mut x = 0usize;
        while x < w {
            if gray[row + x] <= dark_th {
                let start = x;
                while x < w && gray[row + x] <= dark_th {
                    x += 1;
                }
                if x - start >= h_min_run {
                    for cx in start..x {
                        // 위/아래 중 한쪽 이상이 밝으면 표 테두리로 간주 (글자 교차점 두께 보존)
                        let up_bright = gray[(y - 1) * w + cx] > 165;
                        let dn_bright = gray[(y + 1) * w + cx] > 165;
                        if up_bright || dn_bright {
                            to_clear.push(row + cx);
                        }
                    }
                }
            } else {
                x += 1;
            }
        }
    }

    // 세로 긴 선 탐지
    for x in 1..w.saturating_sub(1) {
        let mut y = 0usize;
        while y < h {
            if gray[y * w + x] <= dark_th {
                let start = y;
                while y < h && gray[y * w + x] <= dark_th {
                    y += 1;
                }
                if y - start >= v_min_run {
                    for cy in start..y {
                        let lt_bright = gray[cy * w + (x - 1)] > 165;
                        let rt_bright = gray[cy * w + (x + 1)] > 165;
                        if lt_bright || rt_bright {
                            to_clear.push(cy * w + x);
                        }
                    }
                }
            } else {
                y += 1;
            }
        }
    }

    for idx in to_clear {
        gray[idx] = 244;
    }
}

pub fn is_image_path(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp"
        ),
        None => false,
    }
}

/// 이미지 바이트를 RGBA8 픽셀 버퍼로 디코딩한다 (GUI 미리보기용, max_edge 이하로 축소).
pub fn decode_rgba8_preview(bytes: &[u8], max_edge: u32) -> CoreResult<(u32, u32, Vec<u8>)> {
    let dec = decode_oriented_bytes(bytes)?;
    let img = if dec.image.width().max(dec.image.height()) > max_edge {
        dec.image
            .resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
    } else {
        dec.image
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((w, h, rgba.into_raw()))
}

/// RGBA8 버퍼를 시계방향 90° 회전한다 (GUI 검수 미리보기 회전용).
pub fn rotate_rgba8_cw90(w: u32, h: u32, src: &[u8]) -> (u32, u32, Vec<u8>) {
    let uw = w as usize;
    let uh = h as usize;
    let mut dst = vec![0u8; uw * uh * 4];
    for y in 0..uh {
        for x in 0..uw {
            let si = (y * uw + x) * 4;
            let dx = uh - 1 - y;
            let dy = x;
            let di = (dy * uh + dx) * 4;
            dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    (h, w, dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    #[test]
    fn orientation_transform_shapes() {
        let img = DynamicImage::new_rgb8(4, 2);
        assert_eq!(apply_orientation(&img, 1).dimensions(), (4, 2));
        assert_eq!(apply_orientation(&img, 6).dimensions(), (2, 4));
        assert_eq!(apply_orientation(&img, 8).dimensions(), (2, 4));
        assert_eq!(apply_orientation(&img, 3).dimensions(), (4, 2));
        assert_eq!(apply_orientation(&img, 99).dimensions(), (4, 2));
    }

    #[test]
    fn exif_datetime_parsing() {
        // EXIF 원표기(콜론)와 display_as 정규화표기(하이픈) 모두 파싱되어야 한다.
        let expect = NaiveDateTime::parse_from_str("2026:12:11 09:30:00", "%Y:%m:%d %H:%M:%S").unwrap();
        assert_eq!(parse_exif_datetime("2026:12:11 09:30:00"), Some(expect));
        assert_eq!(parse_exif_datetime("2026-12-11 09:30:00"), Some(expect));
        assert_eq!(parse_exif_datetime(" 2026:12:11 09:30:00\0"), Some(expect));
        assert_eq!(parse_exif_datetime("not-a-date"), None);
    }

    #[test]
    fn resize_and_encode() {
        let img = DynamicImage::new_rgb8(4000, 3000);
        let p = finish(img, ExifInfo::default()).unwrap();
        assert_eq!(p.width, 1280);
        assert_eq!(p.height, 960);
        assert!(p.bytes.len() > 100, "jpeg bytes={}", p.bytes.len());
        assert!(p.bytes.starts_with(&[0xFF, 0xD8]), "JPEG SOI");
        // 재처리 (바이트 입력) 왕복
        let p2 = process_image_bytes(&p.bytes).unwrap();
        assert_eq!(p2.width, 1280);
    }

    #[test]
    fn detect_sticker_rois_finds_bright_label_on_dark_and_beige() {
        for bg in [image::Rgb([40, 42, 46]), image::Rgb([178, 174, 168])] {
            let mut buf = image::RgbImage::from_pixel(800, 600, bg);
            // 세로형 은백색 스티커(60x200, 외곽 4px 여백 + 내부 어두운 글자/표 줄 패턴)
            for y in 200..400 {
                for x in 360..420 {
                    let inside = x >= 364 && x < 416 && y >= 204 && y < 396;
                    let is_ink = inside && ((x % 14 == 0 && y % 4 != 0) || (y % 20 == 0 && x % 4 != 0));
                    buf.put_pixel(
                        x,
                        y,
                        if is_ink {
                            image::Rgb([30, 30, 30])
                        } else {
                            image::Rgb([238, 238, 238])
                        },
                    );
                }
            }
            let img = DynamicImage::ImageRgb8(buf);
            let rois = detect_sticker_rois(&img, 4);
            assert!(
                !rois.is_empty(),
                "배경 {:?}에서 밝은 스티커 ROI를 감지해야 함",
                bg
            );
            let top = &rois[0];
            assert!(
                top.x <= 370 && top.x + top.w >= 410 && top.y <= 210 && top.y + top.h >= 390,
                "ROI가 스티커 영역을 포함해야 함: {:?}",
                top
            );
        }
    }

    #[test]
    fn clahe_and_unsharp_preserve_dimensions_and_improve_local_contrast() {
        // 좌측 어두운 저대비 그라데이션(35..75) + 우측 밝은 반사광 저대비 그라데이션(185..225) 합성 이미지
        let mut buf = image::RgbImage::new(128, 128);
        for y in 0..128 {
            for x in 0..128 {
                let is_stroke = (x % 8 < 2) && (y % 12 < 8);
                let grad = ((x % 64) / 4 + (y / 8)) as u8; // 0..31 자연스러운 조명 변화
                let v = if x < 64 {
                    if is_stroke { 32 } else { 52 + grad }
                } else if is_stroke {
                    180
                } else {
                    204 + (grad / 2)
                };
                buf.put_pixel(x, y, image::Rgb([v, v, v]));
            }
        }
        let img = DynamicImage::ImageRgb8(buf.clone());
        let orig_dark_diff = buf.get_pixel(20, 16)[0] as i32 - buf.get_pixel(16, 16)[0] as i32;
        let orig_bright_diff = buf.get_pixel(100, 16)[0] as i32 - buf.get_pixel(96, 16)[0] as i32;

        let enh = enhance_for_ocr(&img);
        assert_eq!(enh.dimensions(), (128, 128));
        // CLAHE + 언샤프 후 어두운 영역과 밝은 영역 모두 원본보다 국소 대비가 확장되어야 함
        let rgb = enh.to_rgb8();
        let dark_diff = rgb.get_pixel(20, 16)[0] as i32 - rgb.get_pixel(16, 16)[0] as i32;
        let bright_diff = rgb.get_pixel(100, 16)[0] as i32 - rgb.get_pixel(96, 16)[0] as i32;
        assert!(
            dark_diff > orig_dark_diff && bright_diff > orig_bright_diff,
            "국소 대비 확장 기대: dark {} -> {}, bright {} -> {}",
            orig_dark_diff,
            dark_diff,
            orig_bright_diff,
            bright_diff
        );
    }

    #[test]
    fn dewatermark_and_grid_suppression_preserve_black_text() {
        // 흰 배경 + 파란 RFID 워터마크 + 가로 긴 표 테두리선 + 짧은 검은 글자 획
        let mut buf = image::RgbImage::from_pixel(200, 100, image::Rgb([242, 242, 242]));
        // 파란 워터마크 영역 (x=10..60, y=10..30)
        for y in 10..30 {
            for x in 10..60 {
                buf.put_pixel(x, y, image::Rgb([110, 155, 225]));
            }
        }
        // 가로 긴 표 테두리선 (y=50, x=10..180 = 85% 폭)
        for x in 10..180 {
            buf.put_pixel(x, 50, image::Rgb([25, 25, 25]));
        }
        // 짧은 검은 글자 획 (x=100..112, y=70..73)
        for y in 70..73 {
            for x in 100..112 {
                buf.put_pixel(x, y, image::Rgb([20, 20, 20]));
            }
        }
        let img = DynamicImage::ImageRgb8(buf);
        let out = dewatermark_blue_rfid(&img).to_rgb8();

        // 파란 워터마크는 밝게 제거되고, 가로 긴 테두리는 억제되며, 짧은 검은 글자 획은 선명하게 남아야 한다.
        assert!(out.get_pixel(30, 20)[0] > 180, "워터마크 밝기={}", out.get_pixel(30, 20)[0]);
        assert!(out.get_pixel(90, 50)[0] > 180, "긴 표 테두리 밝기={}", out.get_pixel(90, 50)[0]);
        assert!(out.get_pixel(106, 71)[0] < 90, "글자 획 밝기={}", out.get_pixel(106, 71)[0]);
    }
}
