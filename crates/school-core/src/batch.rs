//! 앱1 대량 사진 AI 일괄 매칭 파이프라인 (plan.md §3.2).
//!
//! 1단계 EXIF 시간 군집화 -> 2단계 스티커/외형 판별 -> 3단계 QR·OCR 판독+DB 매칭
//! -> 4단계 동반 외형 사진 자동 귀속.
//!
//! OCR 엔진은 트레이트로 분리한다. 기본 엔진([QrOcrEngine])은 QR을 실제로
//! 판독하며, PP-OCRv5 모바일 ONNX 모델(det+한글 rec+사전, 약 18MB)을
//! `models/`에 배치하면 [OnnxOcrEngine]이 QR 폴백과 함께 실제 OCR 추론을 수행한다
//! (모델 받기: `scripts/download_models.ps1`). 모델이 없는 환경에서는 인식 곤란
//! 사진을 검수 큐로 분류하는 것이 정직한 동작이므로, 모델 부재 시 오류가 아닌
//! "미인식"으로 처리하고 사유를 남긴다.

use crate::db::Db;
use crate::error::CoreResult;
use crate::image_proc::{
    crop_roi_plain, decode_oriented_bytes, decode_oriented_file, decode_qr_texts,
    decode_qr_texts_from_image, detect_sticker_rois, dewatermark_blue_rfid, encode_for_storage,
    enhance_for_ocr, has_blue_rfid_watermark, is_image_path, process_image_file, read_exif,
    ProcessedImage,
};
use crate::match_engine::{
    extract_id_tokens, find_candidates, find_candidates_with_context, ocr_weighted_similarity,
    parse_sticker_text, select_auto_match, ParsedSticker, AUTO_MATCH_THRESHOLD,
};
use crate::model::{Asset, ROLE_DAMAGE, ROLE_STICKER, ROLE_WHOLE};
use chrono::NaiveDateTime;
use image::DynamicImage;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// 사진 1장의 사전 정보 (파일명·EXIF)
#[derive(Debug, Clone)]
pub struct PhotoFile {
    pub path: PathBuf,
    pub file_name: String,
    pub captured_at: Option<NaiveDateTime>,
}

/// 2단계 판별 결과
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoKind {
    Sticker,
    Whole,
    Damage,
    Unknown,
}

impl PhotoKind {
    pub fn role(&self) -> &'static str {
        match self {
            PhotoKind::Sticker => ROLE_STICKER,
            PhotoKind::Whole => ROLE_WHOLE,
            PhotoKind::Damage => ROLE_DAMAGE,
            PhotoKind::Unknown => ROLE_WHOLE,
        }
    }
}

/// 파일명 휴리스틱 판별 (모델이 없을 때의 1차 판별).
/// '스티커/라벨/번호/바코드' 포함 -> 스티커, '파손/고장' -> 파손증빙,
/// '전체/외형' 포함 -> 물품전체, 그 외 Unknown.
pub fn classify_by_filename(name: &str) -> PhotoKind {
    let n = name.to_lowercase();
    let negated_sticker = [
        "non_sticker",
        "non-sticker",
        "nonsticker",
        "no_sticker",
        "no-sticker",
        "nosticker",
        "무스티커",
        "비스티커",
    ]
    .iter()
    .any(|k| n.contains(k));
    if !negated_sticker
        && ["스티커", "라벨", "label", "sticker", "바코드", "번호판"]
            .iter()
            .any(|k| n.contains(k))
    {
        PhotoKind::Sticker
    } else if ["파손", "고장", "damage", "broken"].iter().any(|k| n.contains(k)) {
        PhotoKind::Damage
    } else if ["전체", "외형", "whole", "front"].iter().any(|k| n.contains(k)) {
        PhotoKind::Whole
    } else {
        PhotoKind::Unknown
    }
}

/// 고해상도 OCR/QR 판독 상세 결과 (회전·ROI·구조화 파싱 포함).
#[derive(Debug, Clone, Default, Serialize)]
pub struct OcrOutcome {
    pub text: String,
    pub has_qr: bool,
    pub used_rotation_deg: u16,
    pub used_roi_crop: bool,
    /// 스티커 영역이 전체 사진에서 차지하는 비율 (0.0~1.0)
    pub sticker_area_ratio: f32,
    pub parsed: ParsedSticker,
}

/// OCR 엔진 인터페이스. 인식 실패 시 None (예외가 아닌 검수 대상 신호).
pub trait OcrEngine: Send + Sync {
    fn recognize(&self, path: &Path, processed_jpeg: &[u8]) -> Option<String>;
    /// 원본 고해상도 이미지에서 QR + 다단계 ROI/회전 OCR을 수행한다.
    fn recognize_image(&self, path: &Path, img: &DynamicImage) -> Option<OcrOutcome> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let rgb = img.to_rgb8();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90)
            .encode_image(&rgb)
            .ok()?;
        let text = self.recognize(path, &buf.into_inner())?;
        let parsed = parse_sticker_text(&text);
        Some(OcrOutcome {
            text,
            has_qr: false,
            used_rotation_deg: 0,
            used_roi_crop: false,
            sticker_area_ratio: 0.5,
            parsed,
        })
    }
    fn name(&self) -> &str;
    /// 모델 준비 상태 설명 (UI 표시용). 모델 부재 시 그 사유를 반환한다.
    fn status_note(&self) -> String;
}

/// QR 판독 엔진 (실제 동작).
pub struct QrOcrEngine;
impl OcrEngine for QrOcrEngine {
    fn recognize(&self, _path: &Path, processed_jpeg: &[u8]) -> Option<String> {
        let texts = decode_qr_texts(processed_jpeg);
        if texts.is_empty() {
            None
        } else {
            Some(texts.join("\n"))
        }
    }
    fn recognize_image(&self, _path: &Path, img: &DynamicImage) -> Option<OcrOutcome> {
        let texts = decode_qr_texts_from_image(img);
        if texts.is_empty() {
            return None;
        }
        let text = texts.join("\n");
        let parsed = parse_sticker_text(&text);
        Some(OcrOutcome {
            text,
            has_qr: true,
            used_rotation_deg: 0,
            used_roi_crop: false,
            sticker_area_ratio: 1.0,
            parsed,
        })
    }
    fn name(&self) -> &str {
        "QR 판독(rqrr)"
    }
    fn status_note(&self) -> String {
        "QR 판독 엔진 사용 중 (PP-OCRv5 ONNX 모델 없음: scripts/download_models.ps1 로 models/ 에 모델 다운로드 시 OCR 활성화)".into()
    }
}

/// PP-OCRv5 모델 파일명 (기본 모바일 det 약 4.6MB + 한글 rec 약 12.8MB + 사전).
/// 고성능 선택 모델(`pp-ocrv5_server_det.onnx`, `pp-lcnet_*_textline_ori.onnx`)이
/// `models/`에 함께 있으면 자동으로 우선 사용한다 (`scripts/download_models.ps1 -HighAccuracy`).
/// 출처·SHA-256은 `scripts/download_models.ps1`에 고정되어 있다.
pub const PPOCR_DET_FILE: &str = "pp-ocrv5_mobile_det.onnx";
pub const PPOCR_SERVER_DET_FILE: &str = "pp-ocrv5_server_det.onnx";
pub const PPOCR_REC_FILE: &str = "korean_pp-ocrv5_mobile_rec.onnx";
pub const PPOCR_DICT_FILE: &str = "ppocrv5_korean_dict.txt";
pub const PPOCR_TEXTLINE_ORI_LARGE_FILE: &str = "pp-lcnet_x1_0_textline_ori.onnx";

/// 프로세스 공용 OCR 세션 캐시 (디렉터리별 1회만 구축).
/// 앱1은 배치 시작 시 1회, 앱2 서버는 요청마다 엔진을 새로 만들어도
/// ONNX 세션 구축 비용은 최초 1회만 든다.
type SharedOcr = Result<std::sync::Arc<oar_ocr::oarocr::OAROCR>, String>;
static OCR_CACHE: std::sync::Mutex<Option<(PathBuf, SharedOcr)>> = std::sync::Mutex::new(None);

/// ONNX OCR 엔진 ([OcrEngine] 구현체): PP-OCRv5 모바일 det+한글 rec 추론.
///
/// 판독 순서: ① QR(rqrr) 정확 매칭 우선 ② ONNX OCR(det→crop→CTC rec).
/// 모델이 없거나 로드/추론에 실패하면 None을 반환해 호출자를 검수 큐로 보낸다
/// — 없는 모델로 인식한 척하지 않는다.
pub struct OnnxOcrEngine {
    pub models_dir: PathBuf,
}

impl OnnxOcrEngine {
    pub fn new(models_dir: PathBuf) -> Self {
        OnnxOcrEngine { models_dir }
    }
    /// 모델 디렉터리 결정: `SCHOOL_MODELS_DIR` 환경변수 > exe 옆 `models/` >
    /// 현재 작업 디렉터리 `models/` (개발 시 저장소 루트 models/를 찾기 위함).
    /// 어느 쪽에도 모델이 없으면 exe 옆 `models/`를 기본값으로 돌려준다.
    pub fn default_dir() -> PathBuf {
        if let Ok(env) = std::env::var("SCHOOL_MODELS_DIR") {
            if !env.trim().is_empty() {
                return PathBuf::from(env);
            }
        }
        let exe_models = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("models")));
        let cwd_models = Some(PathBuf::from("models"));
        for cand in [exe_models.clone(), cwd_models] {
            if let Some(d) = &cand {
                if (d.join(PPOCR_SERVER_DET_FILE).exists() || d.join(PPOCR_DET_FILE).exists())
                    && d.join(PPOCR_REC_FILE).exists()
                    && d.join(PPOCR_DICT_FILE).exists()
                {
                    return d.clone();
                }
            }
        }
        exe_models.unwrap_or_else(|| PathBuf::from("models"))
    }
    /// 활성 텍스트 검출 모델 경로: 고정밀 서버 det(`pp-ocrv5_server_det.onnx`) 우선, 없으면 모바일 det.
    pub fn det_model_path(&self) -> PathBuf {
        let server = self.models_dir.join(PPOCR_SERVER_DET_FILE);
        if server.exists() {
            server
        } else {
            self.models_dir.join(PPOCR_DET_FILE)
        }
    }
    /// 선택 텍스트라인 방향 분류 모델 경로 (고정밀 x1_0 모델이 배치된 경우에만 활성화;
    /// 초소형 x0_25는 치수 표기·짧은 한글 셀을 180° 오반전할 수 있어 자동 활성에서 제외).
    pub fn textline_ori_path(&self) -> Option<PathBuf> {
        let p = self.models_dir.join(PPOCR_TEXTLINE_ORI_LARGE_FILE);
        if p.exists() {
            Some(p)
        } else {
            None
        }
    }
    /// det/rec/dict 3종이 모두 존재하는지.
    pub fn is_available(&self) -> bool {
        self.det_model_path().exists()
            && self.models_dir.join(PPOCR_REC_FILE).exists()
            && self.models_dir.join(PPOCR_DICT_FILE).exists()
    }
    /// 공용 세션 가져오기 (없으면 구축 후 캐시). 성공한 세션만 캐시해 모델 추가 후 재시도를 허용한다.
    fn shared_ocr(&self) -> SharedOcr {
        let mut guard = OCR_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((dir, cached)) = &*guard {
            if *dir == self.models_dir && cached.is_ok() {
                return cached.clone();
            }
        }
        let det_path = self.det_model_path();
        let ori_path = self.textline_ori_path();
        let built = (|| {
            use oar_ocr::domain::tasks::TextDetectionConfig;
            use oar_ocr::oarocr::{CropStrategy, OAROCRBuilder};
            use oar_ocr::processors::LimitType;

            // 표·소형 인쇄 라벨 최적화 검출 설정:
            // - limit_side_len=1600: 기본값 960으로 인한 고해상도 축소/숫자 손실 방지
            // - unclip_ratio=1.55: 기본값 2.0으로 인한 표 세로선/옆 열 침범 방지
            // - box_threshold=0.45 / score_threshold=0.25: 반사광·스크래치 구간 텍스트 누락 방지
            let det_cfg = TextDetectionConfig {
                score_threshold: 0.25,
                box_threshold: 0.45,
                unclip_ratio: 1.55,
                max_candidates: 2000,
                limit_side_len: Some(1600),
                limit_type: Some(LimitType::Max),
                max_side_len: Some(2560),
            };
            let mut builder = OAROCRBuilder::new(
                det_path,
                self.models_dir.join(PPOCR_REC_FILE),
                self.models_dir.join(PPOCR_DICT_FILE),
            )
            .text_detection_config(det_cfg)
            // 기울어진 스티커 텍스트 박스를 바이큐빅 투시 보정으로 선명하게 추출
            .crop_strategy(CropStrategy::PerspectiveCubic)
            // 1.5° 이상 기울어진 텍스트 행 자동 각도 보정 후 재검출
            .deskew_threshold(Some(1.5))
            // 표 세로 구분선 및 열 간격 자동 분할 (인접 셀 붙음 완화)
            .split_column_gutters(true)
            .split_line_gaps(true);

            if let Some(ori) = ori_path {
                builder = builder.with_text_line_orientation_classification(ori);
            }

            builder
                .build()
                .map(std::sync::Arc::new)
                .map_err(|e| e.to_string())
        })();
        if built.is_ok() {
            *guard = Some((self.models_dir.clone(), built.clone()));
        }
        built
    }
}

#[derive(Debug, Clone)]
struct OcrPass {
    lines: Vec<(String, f32)>,
    text: String,
    avg_conf: f32,
}

fn run_ppocr_pass(ocr: &oar_ocr::oarocr::OAROCR, img: &DynamicImage) -> Option<OcrPass> {
    let rgb = img.to_rgb8();
    let results = ocr.predict(vec![rgb]).ok()?;
    let mut lines: Vec<(String, f32)> = Vec::new();
    if let Some(page) = results.first() {
        for region in &page.text_regions {
            if let Some(text) = region.text.as_deref() {
                let t = text.trim();
                if !t.is_empty() {
                    let conf = region.confidence.unwrap_or(0.5);
                    lines.push((t.to_string(), conf));
                }
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let avg_conf = lines.iter().map(|(_, c)| *c).sum::<f32>() / lines.len() as f32;
    let text = lines
        .iter()
        .map(|(s, _)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Some(OcrPass {
        lines,
        text,
        avg_conf,
    })
}

/// 두 보완적 OCR 패스(예: 원본 vs CLAHE+언샤프 / 블루 워터마크 제거)를 신뢰도 기반으로 융합한다.
/// 유사한 줄끼리는 CTC 신뢰도가 더 높은 판독을 우선 채택하고, 서로 보완되는 고유 줄은 보존한다.
fn merge_ocr_passes(primary: &OcrPass, secondary: &OcrPass) -> OcrPass {
    let mut merged: Vec<(String, f32)> = primary.lines.clone();
    for (s_line, s_conf) in &secondary.lines {
        if s_line.chars().count() < 2 {
            continue;
        }
        let mut matched_idx = None;
        for (idx, (m_line, _)) in merged.iter().enumerate() {
            if m_line == s_line {
                matched_idx = Some((idx, true));
                break;
            }
            if ocr_weighted_similarity(m_line, s_line) >= 0.78 {
                matched_idx = Some((idx, false));
                break;
            }
        }
        match matched_idx {
            Some((idx, true)) => {
                if *s_conf > merged[idx].1 {
                    merged[idx].1 = *s_conf;
                }
            }
            Some((idx, false)) => {
                // 더 높은 신뢰도 판독을 앞세우되, 구조화 필드(분류번호·날짜·교실) 추출을 위해
                // 신뢰도 차가 작으면 보조 줄도 보존해 다중 패스 합의를 유지한다.
                if *s_conf > merged[idx].1 + 0.03 {
                    let prev = merged[idx].clone();
                    merged[idx] = (s_line.clone(), *s_conf);
                    if prev.0.chars().count() >= 4 && !merged.iter().any(|(x, _)| x == &prev.0) {
                        merged.push(prev);
                    }
                } else if s_line.chars().count() >= 4 && !merged.iter().any(|(x, _)| x == s_line) {
                    merged.push((s_line.clone(), *s_conf));
                }
            }
            None => {
                merged.push((s_line.clone(), *s_conf));
            }
        }
    }
    let avg_conf = if merged.is_empty() {
        0.0
    } else {
        merged.iter().map(|(_, c)| *c).sum::<f32>() / merged.len() as f32
    };
    let text = merged
        .iter()
        .map(|(s, _)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    OcrPass {
        lines: merged,
        text,
        avg_conf,
    }
}

fn rotate_deg(img: &DynamicImage, deg: u16) -> DynamicImage {
    match deg {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img.clone(),
    }
}

fn cap_long_edge(img: &DynamicImage, max_edge: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w.max(h) > max_edge {
        img.resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    }
}

fn is_strong_sticker(parsed: &ParsedSticker) -> bool {
    !parsed.class_nos_8_8.is_empty()
        || !parsed.item_id_suffixes_8.is_empty()
        || (!parsed.class_nos_fuzzy.is_empty()
            && (!parsed.acq_dates.is_empty() || parsed.life_years.is_some() || parsed.anchor_hits >= 1))
        || parsed.anchor_hits >= 2
}

fn is_complete_sticker(parsed: &ParsedSticker) -> bool {
    (!parsed.class_nos_8_8.is_empty() || !parsed.item_id_suffixes_8.is_empty())
        && (!parsed.acq_dates.is_empty() || !parsed.room_numbers.is_empty() || parsed.anchor_hits >= 2)
}

fn sticker_text_quality(parsed: &ParsedSticker, text: &str) -> usize {
    parsed.class_nos_8_8.len() * 120
        + parsed.item_id_suffixes_8.len() * 95
        + parsed.class_nos_fuzzy.len() * 80
        + parsed.acq_dates.len() * 45
        + parsed.room_numbers.len() * 25
        + parsed.room_words.len() * 12
        + parsed.anchor_hits * 18
        + parsed.prices.len() * 15
        + parsed.model_tokens.len() * 10
        + usize::from(parsed.life_years.is_some()) * 20
        + extract_id_tokens(text).len() * 10
        + (text.chars().count().min(120) / 10)
}

fn merge_extra_lines(primary: &str, secondary: &str) -> String {
    let mut out = primary.trim().to_string();
    for line in secondary.lines() {
        let l = line.trim();
        if l.chars().count() < 3 {
            continue;
        }
        if !out.contains(l) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(l);
        }
    }
    out
}

impl OcrEngine for OnnxOcrEngine {
    fn recognize(&self, path: &Path, processed_jpeg: &[u8]) -> Option<String> {
        if let Ok(dec) = decode_oriented_bytes(processed_jpeg) {
            return self.recognize_image(path, &dec.image).map(|o| o.text);
        }
        let qr = QrOcrEngine;
        if let Some(text) = qr.recognize(path, processed_jpeg) {
            return Some(text);
        }
        let ocr = self.shared_ocr().ok()?;
        let img = oar_ocr::utils::image::load_image_from_memory(processed_jpeg).ok()?;
        let results = ocr.predict(vec![img]).ok()?;
        let mut lines: Vec<String> = Vec::new();
        if let Some(page) = results.first() {
            for region in &page.text_regions {
                if let Some(text) = region.text.as_deref() {
                    let t = text.trim();
                    if !t.is_empty() {
                        lines.push(t.to_string());
                    }
                }
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    /// 3단계 조기종료 고해상도 OCR 파이프라인:
    /// - Tier 0: 원본 고해상도 QR + 정방향(0°) PP-OCRv5 (근접 정방향 스티커 즉시 종료)
    /// - Tier 1: 원본 고해상도 밝은 스티커 ROI 크롭 + 종횡비 기반 회전(세로 스티커 → 90°/270° 우선)
    /// - Tier 2: 전체 프레임 90°/270°/180° 회전 폴백 (ROI가 놓친 회전 사진 구제)
    fn recognize_image(&self, _path: &Path, img: &DynamicImage) -> Option<OcrOutcome> {
        // Tier 0-a: 고해상도 QR 우선
        let qr_texts = decode_qr_texts_from_image(img);
        if !qr_texts.is_empty() {
            let text = qr_texts.join("\n");
            let parsed = parse_sticker_text(&text);
            return Some(OcrOutcome {
                text,
                has_qr: true,
                used_rotation_deg: 0,
                used_roi_crop: false,
                sticker_area_ratio: 1.0,
                parsed,
            });
        }

        let ocr = self.shared_ocr().ok()?;
        // 우선순위 키: (complete_sticker, strong_sticker, quality) 순으로 비교해
        // 완전한 스티커 판독이 잡음 많은 배경 텍스트에 덮이거나 버려지지 않도록 보장한다.
        let mut best: Option<((bool, bool, usize), OcrOutcome)> = None;
        let mut base_text = String::new();

        let consider = |best: &mut Option<((bool, bool, usize), OcrOutcome)>,
                        text: String,
                        deg: u16,
                        used_roi: bool,
                        area_ratio: f32|
         -> bool {
            let parsed = parse_sticker_text(&text);
            let q = sticker_text_quality(&parsed, &text);
            let complete = is_complete_sticker(&parsed);
            let strong = is_strong_sticker(&parsed);
            let rank = (complete, strong, q);
            if best.as_ref().is_none_or(|(br, _)| rank > *br) {
                *best = Some((
                    rank,
                    OcrOutcome {
                        text,
                        has_qr: false,
                        used_rotation_deg: deg,
                        used_roi_crop: used_roi,
                        sticker_area_ratio: area_ratio,
                        parsed,
                    },
                ));
            }
            complete
        };

        // Tier 0-b: 정방향(0°) 고해상도(최대 1920px) 1차 추론 + 보완 화질 보정(블루 워터마크 제거 또는 CLAHE+언샤프) 신뢰도 융합
        let t0_img = cap_long_edge(img, 1920);
        let has_blue_wm = has_blue_rfid_watermark(&t0_img);
        let t0_pass = run_ppocr_pass(&ocr, &t0_img);
        let mut t0_complete = false;
        let mut t0_has_sticker_cue = false;
        if let Some(ref p0) = t0_pass {
            base_text = p0.text.clone();
            let parsed0 = parse_sticker_text(&p0.text);
            t0_has_sticker_cue = is_strong_sticker(&parsed0)
                || parsed0.anchor_hits >= 1
                || !parsed0.acq_dates.is_empty()
                || !parsed0.class_nos_fuzzy.is_empty();
            t0_complete = consider(&mut best, p0.text.clone(), 0, false, 0.55);
            if t0_complete && !has_blue_wm && p0.avg_conf >= 0.90 {
                return best.map(|(_, o)| o);
            }
        }
        if has_blue_wm {
            let clean_t0 = dewatermark_blue_rfid(&t0_img);
            if let Some(bp) = run_ppocr_pass(&ocr, &clean_t0) {
                let merged = match &t0_pass {
                    Some(p0) => merge_ocr_passes(&bp, p0),
                    None => bp,
                };
                base_text = merged.text.clone();
                if consider(&mut best, merged.text, 0, false, 0.55) {
                    return best.map(|(_, o)| o);
                }
            }
        } else if t0_has_sticker_cue && (!t0_complete || t0_pass.as_ref().is_some_and(|p| p.avg_conf < 0.90)) {
            // 파란 워터마크가 없어도 근접 스티커의 반사광·저대비·표선 오인식을 줄이기 위해
            // CLAHE + 언샤프 보정본으로 2차 추론 후 CTC 신뢰도 기반으로 융합한다.
            let enh_t0 = enhance_for_ocr(&t0_img);
            if let Some(ep) = run_ppocr_pass(&ocr, &enh_t0) {
                let merged = match &t0_pass {
                    Some(p0) => merge_ocr_passes(p0, &ep),
                    None => ep,
                };
                base_text = merged.text.clone();
                if consider(&mut best, merged.text.clone(), 0, false, 0.55) {
                    return best.map(|(_, o)| o);
                }
            }
        }
        if best.as_ref().is_some_and(|((complete, _, _), _)| *complete) {
            return best.map(|(_, o)| o);
        }

        // Tier 1: 원본 고해상도에서 밝은 직사각형 RFID 스티커 ROI 탐지 → 640px+ CatmullRom 확대 + 원색/CLAHE 이중 뷰 신뢰도 융합
        let rois = detect_sticker_rois(img, 6);
        for roi in &rois {
            let crop_plain = crop_roi_plain(img, roi);
            let angles: &[u16] = if crop_plain.height() as f32 > crop_plain.width() as f32 * 1.15 {
                // 세로로 길게 찍힌 스티커(90° 회전 촬영)는 90° CW → 270° CW → 0° 순으로 판독
                &[90, 270, 0]
            } else {
                &[0, 180]
            };
            for &deg in angles {
                let rot_plain = rotate_deg(&crop_plain, deg);
                let mut roi_pass = run_ppocr_pass(&ocr, &rot_plain);
                let plain_parsed = roi_pass.as_ref().map(|p| parse_sticker_text(&p.text));
                let plain_rich = plain_parsed.as_ref().is_some_and(|p| {
                    !p.class_nos_8_8.is_empty()
                        && !p.acq_dates.is_empty()
                        && !p.room_numbers.is_empty()
                });
                let has_wm = has_blue_rfid_watermark(&rot_plain);
                // 원색 크롭에서 스티커 신호가 잡혔으나 필드(8-8·날짜·호수)가 비었거나 신뢰도가 낮으면
                // 보완 뷰(파란 워터마크 제거 또는 CLAHE+언샤프)를 병행해 신뢰도 기반으로 융합한다.
                let plain_has_cue = plain_parsed.as_ref().is_some_and(|p| {
                    is_strong_sticker(p) || p.anchor_hits >= 1 || !p.acq_dates.is_empty()
                });
                if has_wm {
                    let clean_rot = dewatermark_blue_rfid(&rot_plain);
                    if let Some(bp) = run_ppocr_pass(&ocr, &clean_rot) {
                        roi_pass = Some(match roi_pass {
                            Some(rp) => merge_ocr_passes(&bp, &rp),
                            None => bp,
                        });
                    }
                } else if !plain_rich
                    && (plain_has_cue
                        || roi_pass.is_none()
                        || roi_pass.as_ref().is_some_and(|p| p.avg_conf < 0.88))
                {
                    let rot_enh = enhance_for_ocr(&rot_plain);
                    if let Some(ep) = run_ppocr_pass(&ocr, &rot_enh) {
                        roi_pass = Some(match roi_pass {
                            Some(rp) => merge_ocr_passes(&ep, &rp),
                            None => ep,
                        });
                    }
                }
                if let Some(rp) = roi_pass {
                    if consider(&mut best, rp.text, deg, true, roi.area_ratio) {
                        if let Some((_, mut out)) = best {
                            if !base_text.is_empty() {
                                out.text = merge_extra_lines(&out.text, &base_text);
                                out.parsed = parse_sticker_text(&out.text);
                            }
                            return Some(out);
                        }
                    }
                }
            }
        }

        // Tier 2: 아직 스티커 핵심 신호가 없으면 전체 프레임 90°/270°/180° 회전 폴백
        // (EXIF 방향이 누락된 90° 회전 근접 스티커는 0° det·ROI가 모두 비어도 여기서 구제한다.)
        let need_rot_fallback = best
            .as_ref()
            .map(|(_, o)| !is_strong_sticker(&o.parsed))
            .unwrap_or(true);
        if need_rot_fallback {
            let t2_base = cap_long_edge(img, 1440);
            for deg in [90u16, 270u16, 180u16] {
                let rot = rotate_deg(&t2_base, deg);
                if let Some(tp) = run_ppocr_pass(&ocr, &rot) {
                    if consider(&mut best, tp.text, deg, false, 0.35) {
                        break;
                    }
                    if best
                        .as_ref()
                        .is_some_and(|(_, o)| is_strong_sticker(&o.parsed))
                    {
                        break;
                    }
                }
            }
        }

        best.map(|(_, mut out)| {
            if !base_text.is_empty() && out.used_roi_crop {
                out.text = merge_extra_lines(&out.text, &base_text);
                out.parsed = parse_sticker_text(&out.text);
            }
            out
        })
    }

    fn name(&self) -> &str {
        if self.models_dir.join(PPOCR_SERVER_DET_FILE).exists() {
            "PP-OCRv5 고정밀 서버det+한글rec ONNX+QR"
        } else {
            "PP-OCRv5 ONNX(한글·표최적화)+QR"
        }
    }
    fn status_note(&self) -> String {
        if !self.is_available() {
            return format!(
                "PP-OCRv5 ONNX 모델 없음 ({}) — QR 판독만 사용, 나머지는 검수 큐로 분류됩니다. scripts/download_models.ps1 로 모델을 받을 수 있습니다",
                self.models_dir.display()
            );
        }
        let det_kind = if self.models_dir.join(PPOCR_SERVER_DET_FILE).exists() {
            "server_det(고정밀)"
        } else {
            "mobile_det"
        };
        let ori_note = if self.textline_ori_path().is_some() {
            "+textline_ori"
        } else {
            ""
        };
        match self.shared_ocr() {
            Ok(_) => format!(
                "PP-OCRv5 ONNX({det_kind}+한글 rec{ori_note}, 표·기울기·CLAHE 보정) 사용 중 — 모델: {}",
                self.models_dir.display()
            ),
            Err(e) => format!(
                "PP-OCRv5 ONNX 모델 로드 실패 ({}) — QR 판독으로 폴백합니다: {}",
                self.models_dir.display(),
                e
            ),
        }
    }
}

/// 기본 엔진 선택: models/ 에 ONNX 3종이 있으면 OnnxOcrEngine, 아니면 QrOcrEngine.
/// 앱1(standalone)·앱2(server/web)·CLI가 모두 이 함수를 공유하므로 한 번의
/// 연결로 두 앱 모두에서 OCR이 동작한다.
pub fn default_engine() -> Box<dyn OcrEngine> {
    let engine = OnnxOcrEngine::new(OnnxOcrEngine::default_dir());
    if engine.is_available() {
        Box::new(engine)
    } else {
        Box::new(QrOcrEngine)
    }
}

/// 폴더 재귀 스캔 (이미지 파일만, 파일명 정렬)
pub fn scan_folder(dir: &Path) -> Vec<PhotoFile> {
    let mut files = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PhotoFile>) {
        let rd = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if is_image_path(&p) {
                let exif = read_exif(&p);
                out.push(PhotoFile {
                    file_name: p
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    captured_at: exif.captured_at,
                    path: p,
                });
            }
        }
    }
    walk(dir, &mut files);
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

/// 1단계: 촬영 시각 기준 군집화 (간격 gap_secs 이내 연속 촬영 = 동일 물품 묶음).
/// 시각 없는 사진은 각자 단독 묶음으로 둔다 (판별·검수 대상).
pub fn cluster_by_time(files: &[PhotoFile], gap_secs: i64) -> Vec<Vec<PhotoFile>> {
    let mut sorted: Vec<PhotoFile> = files.to_vec();
    // 시각 있는 사진부터 시간순, 시각 없는 사진은 뒤에 단독 묶음으로
    sorted.sort_by_key(|f| (f.captured_at.is_none(), f.captured_at));
    let mut clusters: Vec<Vec<PhotoFile>> = Vec::new();
    for f in sorted {
        match (f.captured_at, clusters.last_mut()) {
            (Some(t), Some(last))
                if last.last().and_then(|x| x.captured_at).is_some_and(|lt| {
                    (t - lt).num_seconds().abs() <= gap_secs
                }) =>
            {
                last.push(f);
            }
            _ => clusters.push(vec![f]),
        }
    }
    clusters
}

/// 검수 큐 항목 1건
#[derive(Debug, Clone)]
pub struct ReviewItem {
    pub file_name: String,
    /// 대표 사진 파일 (스티커 또는 비-스티커 외형 사진)
    pub sticker_file: PathBuf,
    /// 같은 군집의 동반 사진 파일들
    pub companion_files: Vec<PathBuf>,
    pub recognized_text: String,
    pub reason: String,
    /// 내장 AI 판별 결과: 스티커 사진 여부
    pub is_sticker: bool,
    /// 내장 AI 추천 사진 구분 (물품전체 / 스티커근접 / 파손증빙)
    pub suggested_role: String,
    /// 추천 후보 (관리번호, 품명, 점수) 상위 5개
    pub candidates: Vec<(String, String, f64)>,
}

#[derive(Debug, Clone, Default)]
pub struct BatchCounts {
    pub total_files: usize,
    pub clusters: usize,
    pub auto_matched: usize,
    pub photos_attached: usize,
    pub review_needed: usize,
    pub recognized: usize,
}

#[derive(Debug, Clone)]
pub struct BatchReport {
    pub counts: BatchCounts,
    pub review: Vec<ReviewItem>,
    pub engine_note: String,
}

/// 내장 AI(QR + PP-OCRv5 + 구조화 파싱) 결과로 스티커 사진 vs 일반(비-스티커) 사진을 판별한다.
/// 반환: `(is_sticker, visual_photo_kind, suggested_role, reason)`
pub fn classify_photo_by_ai(
    outcome: Option<&OcrOutcome>,
    top_candidate_score: f64,
    file_name: &str,
) -> (bool, PhotoKind, &'static str, String) {
    let fname_kind = classify_by_filename(file_name);
    if fname_kind == PhotoKind::Damage {
        return (
            false,
            PhotoKind::Damage,
            ROLE_DAMAGE,
            "파손 증빙 사진(파일명) — 수동 연결 필요".into(),
        );
    }

    if let Some(o) = outcome {
        if o.has_qr {
            return (
                true,
                PhotoKind::Sticker,
                ROLE_STICKER,
                "QR 코드 감지 (스티커)".into(),
            );
        }
        let id_tokens = extract_id_tokens(&o.text);
        let has_id = !o.parsed.class_nos_8_8.is_empty()
            || !o.parsed.item_id_suffixes_8.is_empty()
            || !o.parsed.class_nos_fuzzy.is_empty()
            || !id_tokens.is_empty();
        let has_date_or_life = !o.parsed.acq_dates.is_empty() || o.parsed.life_years.is_some();
        let sticker_detected = !o.parsed.class_nos_8_8.is_empty()
            || !o.parsed.item_id_suffixes_8.is_empty()
            || o.parsed.anchor_hits >= 2
            || (o.parsed.anchor_hits >= 1 && (has_id || has_date_or_life))
            || (!o.parsed.class_nos_fuzzy.is_empty() && has_date_or_life)
            || (top_candidate_score >= 0.78 && has_id);

        if sticker_detected {
            // 근접 스티커(화면을 크게 차지)는 ROLE_STICKER, 전체 기기 속 작은 스티커는 ROLE_WHOLE로 역할 지정
            let (kind, role, note) = if o.sticker_area_ratio >= 0.22 {
                (PhotoKind::Sticker, ROLE_STICKER, "물품 스티커 근접 사진 감지")
            } else {
                (
                    PhotoKind::Whole,
                    ROLE_WHOLE,
                    "물품 전체 사진 속 스티커 감지",
                )
            };
            return (true, kind, role, note.into());
        }
    }

    if fname_kind == PhotoKind::Sticker {
        return (
            true,
            PhotoKind::Sticker,
            ROLE_STICKER,
            "스티커 파일명이나 텍스트 미인식 — 수동 확인 필요".into(),
        );
    }

    (
        false,
        PhotoKind::Whole,
        ROLE_WHOLE,
        "스티커·QR 미감지 (비-스티커 외형 사진) — 물품 검색 후 수동 연결 필요".into(),
    )
}

/// 단일 사진 바이트를 1회 디코딩해 고해상도 AI OCR·스티커 판별·DB 후보 매칭·저장용 압축까지 수행한다.
pub struct AnalyzedPhoto {
    pub processed: ProcessedImage,
    pub is_sticker: bool,
    pub photo_kind: PhotoKind,
    pub suggested_role: &'static str,
    pub classification_reason: String,
    pub ocr_outcome: Option<OcrOutcome>,
    pub candidates: Vec<(Asset, f64)>,
    pub auto_match: Option<(Asset, f64)>,
    pub engine_name: String,
}

/// 단일 이미지 바이트에 대해 고해상도 AI 판독 + 스티커/비-스티커 자동분류 + DB 후보 매칭을 수행한다.
pub fn analyze_image_bytes(
    image_bytes: &[u8],
    file_name: &str,
    engine: &dyn OcrEngine,
    assets: &[Asset],
    active_location: Option<&str>,
    threshold: f64,
) -> CoreResult<AnalyzedPhoto> {
    let dec = decode_oriented_bytes(image_bytes)?;
    let ocr_outcome = engine.recognize_image(Path::new(file_name), &dec.image);
    let (candidates, auto_match) = match &ocr_outcome {
        Some(o) if !o.text.trim().is_empty() => {
            let cands_ref = find_candidates_with_context(assets, &o.text, 8, active_location);
            let auto = select_auto_match(&cands_ref, threshold)
                .map(|(a, s)| (a.clone(), s));
            let cands: Vec<(Asset, f64)> = cands_ref
                .into_iter()
                .map(|(a, s)| (a.clone(), s))
                .collect();
            (cands, auto)
        }
        _ => (Vec::new(), None),
    };
    let top_score = candidates.first().map(|(_, s)| *s).unwrap_or(0.0);
    let (is_sticker, photo_kind, suggested_role, classification_reason) =
        classify_photo_by_ai(ocr_outcome.as_ref(), top_score, file_name);
    // 비-스티커 사진은 자동 매칭을 금지하고 반드시 수동 검수로 보낸다.
    let auto_match = if is_sticker { auto_match } else { None };
    let processed = encode_for_storage(&dec.image, dec.exif)?;
    Ok(AnalyzedPhoto {
        processed,
        is_sticker,
        photo_kind,
        suggested_role,
        classification_reason,
        ocr_outcome,
        candidates,
        auto_match,
        engine_name: engine.name().to_string(),
    })
}

/// 폴더 전체 일괄 처리. progress 콜백은 (현재 파일명, 진행률 0~1, 현재 누적 카운트).
pub fn process_folder<F: FnMut(&str, f64, &BatchCounts)>(
    db: &Db,
    dir: &Path,
    engine: &dyn OcrEngine,
    progress: F,
) -> CoreResult<BatchReport> {
    let files = scan_folder(dir);
    process_photo_files(db, &files, engine, progress)
}

/// 선택된 사진 파일 목록 일괄 처리 (폴더 스캔·다중 파일 선택 공용).
pub fn process_photo_files<F: FnMut(&str, f64, &BatchCounts)>(
    db: &Db,
    files: &[PhotoFile],
    engine: &dyn OcrEngine,
    mut progress: F,
) -> CoreResult<BatchReport> {
    let clusters = cluster_by_time(files, 12);
    let assets = db.all_assets()?;
    let mut counts = BatchCounts {
        total_files: files.len(),
        clusters: clusters.len(),
        ..Default::default()
    };
    let mut review: Vec<ReviewItem> = Vec::new();
    let total_steps = files.len().max(1) as f64;
    let mut done_files = 0usize;

    for cluster in &clusters {
        // 군집 내 고해상도 1회 디코딩 + AI 스티커/비-스티커 판별 + 다중 스티커 경계 분할
        struct PhotoEval {
            file: PhotoFile,
            kind: PhotoKind,
            is_sticker: bool,
            role: &'static str,
            reason: String,
            processed: Option<ProcessedImage>,
            text: Option<String>,
            auto_match: Option<(String, f64)>,
            top_cands: Vec<(String, String, f64)>,
        }

        let mut evals: Vec<PhotoEval> = Vec::with_capacity(cluster.len());
        for f in cluster {
            let fname_kind = classify_by_filename(&f.file_name);
            let mut processed_opt = None;
            let mut text_opt = None;
            let mut auto_match = None;
            let mut top_cands = Vec::new();
            let mut is_sticker = false;
            let mut final_kind = fname_kind;
            let mut final_role = fname_kind.role();
            let mut final_reason = "이미지 읽기 실패".to_string();

            if let Ok(dec) = decode_oriented_file(&f.path) {
                let outcome = if fname_kind == PhotoKind::Damage {
                    None
                } else {
                    engine.recognize_image(&f.path, &dec.image)
                };
                if let Some(ref o) = outcome {
                    if !o.text.trim().is_empty() {
                        counts.recognized += 1;
                        let cands = find_candidates(&assets, &o.text, 5);
                        let top_score = cands.first().map(|(_, s)| *s).unwrap_or(0.0);
                        let (st, pk, rl, rs) = classify_photo_by_ai(Some(o), top_score, &f.file_name);
                        is_sticker = st;
                        final_kind = pk;
                        final_role = rl;
                        final_reason = rs;
                        if is_sticker {
                            if let Some((asset, score)) = select_auto_match(&cands, AUTO_MATCH_THRESHOLD) {
                                auto_match = Some((asset.asset_manage_no.clone(), score));
                            }
                        }
                        top_cands = cands
                            .iter()
                            .map(|(a, s)| (a.asset_manage_no.clone(), a.item_name.clone(), *s))
                            .collect();
                        text_opt = Some(o.text.clone());
                    } else {
                        let (st, pk, rl, rs) = classify_photo_by_ai(None, 0.0, &f.file_name);
                        is_sticker = st;
                        final_kind = pk;
                        final_role = rl;
                        final_reason = rs;
                    }
                } else {
                    let (st, pk, rl, rs) = classify_photo_by_ai(None, 0.0, &f.file_name);
                    is_sticker = st;
                    final_kind = pk;
                    final_role = rl;
                    final_reason = rs;
                }
                processed_opt = encode_for_storage(&dec.image, dec.exif).ok();
            }
            evals.push(PhotoEval {
                file: f.clone(),
                kind: final_kind,
                is_sticker,
                role: final_role,
                reason: final_reason,
                processed: processed_opt,
                text: text_opt,
                auto_match,
                top_cands,
            });
            done_files += 1;
            progress(
                &f.file_name,
                (done_files as f64 / total_steps).min(1.0),
                &counts,
            );
        }

        // 같은 시간 군집 안에서 서로 다른 물품 스티커(자동 매칭 ID 또는 스티커 최상위 후보가 다름)가 나오면
        // 경계에서 서브군집으로 분할해 서로 다른 물품이 동반 사진으로 잘못 묶이는 것을 막는다.
        let mut sub_clusters: Vec<Vec<PhotoEval>> = Vec::new();
        let mut current_sub: Vec<PhotoEval> = Vec::new();
        let mut current_sig: Option<String> = None;
        for ev in evals {
            let ev_sig = ev
                .auto_match
                .as_ref()
                .map(|(id, _)| id.clone())
                .or_else(|| {
                    if ev.is_sticker {
                        ev.top_cands
                            .first()
                            .map(|(id, _, _)| id.clone())
                            .or_else(|| Some(format!("__unmatched_sticker:{}", ev.file.file_name)))
                    } else {
                        None
                    }
                });
            if let Some(ref sig) = ev_sig {
                if let Some(ref csig) = current_sig {
                    if csig != sig && !current_sub.is_empty() {
                        sub_clusters.push(std::mem::take(&mut current_sub));
                    }
                }
                current_sig = Some(sig.clone());
            }
            current_sub.push(ev);
        }
        if !current_sub.is_empty() {
            sub_clusters.push(current_sub);
        }

        for mut sub in sub_clusters {
            let matched_idx = sub.iter().position(|e| e.auto_match.is_some());
            if let Some(mi) = matched_idx {
                counts.auto_matched += 1;
                let (manage_no, score) = sub[mi].auto_match.clone().unwrap();
                let sticker_text = sub[mi].text.clone().unwrap_or_default();
                let sticker_path = sub[mi].file.path.clone();
                let sticker_role = sub[mi].role;

                // 대표 사진 저장 (중복 재스캔 방지)
                let sticker_proc = match sub[mi].processed.take() {
                    Some(p) => Ok(p),
                    None => process_image_file(&sticker_path),
                };
                if let Ok(p) = sticker_proc {
                    let captured_at = p
                        .exif
                        .captured_at
                        .or(sub[mi].file.captured_at)
                        .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string())
                        .unwrap_or_default();
                    if !db.has_photo_signature(&manage_no, p.bytes.len() as i64, &captured_at)? {
                        db.add_photo(
                            &manage_no,
                            sticker_role,
                            &p.bytes,
                            &p.thumb_bytes,
                            "image/jpeg",
                            p.width as i64,
                            p.height as i64,
                            &sticker_text,
                            "일괄AI매칭",
                            Some(score),
                            &captured_at,
                        )?;
                        counts.photos_attached += 1;
                    }
                }

                // 4단계: 동반 외형/파손 사진 자동 귀속
                for (idx, ev) in sub.iter_mut().enumerate() {
                    if idx == mi {
                        continue;
                    }
                    let role = match ev.kind {
                        PhotoKind::Damage => ROLE_DAMAGE,
                        PhotoKind::Sticker => ROLE_STICKER,
                        PhotoKind::Whole | PhotoKind::Unknown => ROLE_WHOLE,
                    };
                    let proc_res = match ev.processed.take() {
                        Some(p) => Ok(p),
                        None => process_image_file(&ev.file.path),
                    };
                    if let Ok(p) = proc_res {
                        let captured_at = p
                            .exif
                            .captured_at
                            .or(ev.file.captured_at)
                            .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string())
                            .unwrap_or_default();
                        if !db.has_photo_signature(&manage_no, p.bytes.len() as i64, &captured_at)? {
                            db.add_photo(
                                &manage_no,
                                role,
                                &p.bytes,
                                &p.thumb_bytes,
                                "image/jpeg",
                                p.width as i64,
                                p.height as i64,
                                ev.text.as_deref().unwrap_or(""),
                                "일괄AI매칭",
                                Some(score),
                                &captured_at,
                            )?;
                            counts.photos_attached += 1;
                        }
                    }
                }
            } else {
                // 자동매칭 실패 서브군집 -> 최고 후보 기준 검수 큐 적재
                let best_idx = sub
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| {
                        let sa = a.top_cands.first().map(|c| c.2).unwrap_or(-1.0);
                        let sb = b.top_cands.first().map(|c| c.2).unwrap_or(-1.0);
                        a.is_sticker
                            .cmp(&b.is_sticker)
                            .then_with(|| sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal))
                            .then_with(|| a.text.is_some().cmp(&b.text.is_some()))
                    })
                    .map(|(i, _)| i);
                if let Some(bi) = best_idx {
                    let rep = &sub[bi];
                    let text = rep.text.clone().unwrap_or_default();
                    let reason = if !rep.is_sticker {
                        rep.reason.clone()
                    } else if rep.top_cands.first().map(|c| c.2).unwrap_or(0.0) >= 0.90 {
                        "동일 분류번호·유사 후보 다수 — 후보 중 선택 필요".to_string()
                    } else if rep.top_cands.first().map(|c| c.2).unwrap_or(0.0) > 0.5 {
                        "유사도 낮음 — 후보 중 선택 필요".to_string()
                    } else {
                        "DB 후보를 찾지 못함 — 수동 연결 필요".to_string()
                    };
                    let companions = sub
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| *i != bi)
                        .map(|(_, e)| e.file.path.clone())
                        .collect();
                    review.push(ReviewItem {
                        file_name: rep.file.file_name.clone(),
                        sticker_file: rep.file.path.clone(),
                        companion_files: companions,
                        recognized_text: text,
                        reason,
                        is_sticker: rep.is_sticker,
                        suggested_role: rep.role.to_string(),
                        candidates: rep.top_cands.clone(),
                    });
                }
            }
        }
        counts.review_needed = review.len();
    }
    progress("완료", 1.0, &counts);

    Ok(BatchReport {
        counts,
        review,
        engine_note: engine.status_note(),
    })
}

/// 검수 항목을 사용자가 선택한 물품에 수동 연결한다 (역할: 스티커=스티커근접, 동반=물품전체).
pub fn attach_review_item(db: &Db, item: &ReviewItem, manage_no: &str) -> CoreResult<usize> {
    let mut attached = 0usize;
    let attach = |path: &Path, role: &str, text: &str| -> CoreResult<()> {
        let p = process_image_file(path)?;
        let captured_at = p
            .exif
            .captured_at
            .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string())
            .unwrap_or_default();
        db.add_photo(
            manage_no,
            role,
            &p.bytes,
            &p.thumb_bytes,
            "image/jpeg",
            p.width as i64,
            p.height as i64,
            text,
            "수동첨부",
            None,
            &captured_at,
        )?;
        Ok(())
    };
    let rep_name = item
        .sticker_file
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let rep_role = if !item.suggested_role.trim().is_empty() {
        item.suggested_role.as_str()
    } else if item.is_sticker {
        ROLE_STICKER
    } else {
        match classify_by_filename(&rep_name) {
            PhotoKind::Damage => ROLE_DAMAGE,
            PhotoKind::Sticker => ROLE_STICKER,
            PhotoKind::Whole | PhotoKind::Unknown => ROLE_WHOLE,
        }
    };
    attach(&item.sticker_file, rep_role, &item.recognized_text)?;
    attached += 1;
    for c in &item.companion_files {
        let cname = c
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let crole = classify_by_filename(&cname).role();
        attach(c, crole, "")?;
        attached += 1;
    }
    Ok(attached)
}

/// 단일 사진 1장을 DB 잠금 없이 고해상도 디코딩 + QR/다단계 ROI·회전 OCR 판독만 수행한다.
pub fn recognize_image_bytes(image_bytes: &[u8], engine: &dyn OcrEngine) -> CoreResult<String> {
    let dec = decode_oriented_bytes(image_bytes)?;
    Ok(engine
        .recognize_image(Path::new(""), &dec.image)
        .map(|o| o.text)
        .unwrap_or_default())
}

/// 단일 사진 1장에 대해 후보를 찾는다 (서버 실시간 OCR API·앱2 ②기능1 공용).
/// 반환: (인식 텍스트, 후보 목록)
pub fn recognize_and_match(
    db: &Db,
    image_bytes: &[u8],
    engine: &dyn OcrEngine,
) -> CoreResult<(String, Vec<(crate::model::Asset, f64)>)> {
    let text = recognize_image_bytes(image_bytes, engine)?;
    if text.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let assets = db.all_assets()?;
    let cands: Vec<(crate::model::Asset, f64)> = find_candidates(&assets, &text, 5)
        .into_iter()
        .map(|(a, s)| (a.clone(), s))
        .collect();
    Ok((text, cands))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_classification() {
        assert_eq!(classify_by_filename("IMG_스티커근접.jpg"), PhotoKind::Sticker);
        assert_eq!(classify_by_filename("label_001.jpg"), PhotoKind::Sticker);
        assert_eq!(classify_by_filename("전체외형.jpg"), PhotoKind::Whole);
        assert_eq!(classify_by_filename("파손부위.jpg"), PhotoKind::Damage);
        assert_eq!(classify_by_filename("DSC0001.jpg"), PhotoKind::Unknown);
        assert_eq!(classify_by_filename("plain_non_sticker.png"), PhotoKind::Unknown);
        assert_eq!(classify_by_filename("무스티커_사진.jpg"), PhotoKind::Unknown);
    }

    fn pf(name: &str, secs: Option<i64>) -> PhotoFile {
        PhotoFile {
            path: PathBuf::from(name),
            file_name: name.into(),
            captured_at: secs.map(|s| {
                NaiveDateTime::parse_from_str("2026-01-01 09:00:00", "%Y-%m-%d %H:%M:%S").unwrap()
                    + chrono::Duration::seconds(s)
            }),
        }
    }

    #[test]
    fn time_clustering() {
        let files = vec![pf("a.jpg", Some(0)), pf("b.jpg", Some(8)), pf("c.jpg", Some(40)), pf("d.jpg", None)];
        let clusters = cluster_by_time(&files, 12);
        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0].len(), 2);
    }

    #[test]
    fn qr_engine_note_mentions_onnx() {
        assert!(QrOcrEngine.status_note().contains("ONNX"));
        let e = OnnxOcrEngine::new(PathBuf::from("C:\\nonexistent-models-dir-xyz"));
        assert!(e.status_note().contains("모델 없음"));
        assert!(!e.is_available());
    }

    #[test]
    fn onnx_engine_without_models_returns_none() {
        // 모델이 없는 디렉터리에서는 예외 대신 None(미인식→검수 큐)여야 한다.
        let e = OnnxOcrEngine::new(PathBuf::from("C:\\nonexistent-models-dir-xyz"));
        assert_eq!(e.recognize(Path::new("x.jpg"), b"not an image"), None);
    }

    #[test]
    fn ai_sticker_vs_non_sticker_classification() {
        // 1) 근접 스티커 (화면 비중 0.55) -> 스티커 사진, ROLE_STICKER
        let close_text = "44101501-23234323\n취득일자 2020-01-30(6년)";
        let close = OcrOutcome {
            text: close_text.into(),
            has_qr: false,
            used_rotation_deg: 0,
            used_roi_crop: false,
            sticker_area_ratio: 0.55,
            parsed: parse_sticker_text(close_text),
        };
        let (is_st, kind, role, _) = classify_photo_by_ai(Some(&close), 0.99, "IMG_001.jpg");
        assert!(is_st);
        assert_eq!(kind, PhotoKind::Sticker);
        assert_eq!(role, ROLE_STICKER);

        // 2) 전체 기기 속 작은 스티커 ROI (화면 비중 0.04) -> 스티커 사진, ROLE_WHOLE
        let small = OcrOutcome {
            sticker_area_ratio: 0.04,
            used_roi_crop: true,
            ..close.clone()
        };
        let (is_st2, kind2, role2, _) = classify_photo_by_ai(Some(&small), 0.96, "IMG_002.jpg");
        assert!(is_st2);
        assert_eq!(kind2, PhotoKind::Whole);
        assert_eq!(role2, ROLE_WHOLE);

        // 3) 스티커 없는 일반 외형 사진 (로고만 읽힘) -> 비-스티커 사진
        let plain_text = "SAMSUNG\nWIFI";
        let plain = OcrOutcome {
            text: plain_text.into(),
            has_qr: false,
            used_rotation_deg: 0,
            used_roi_crop: false,
            sticker_area_ratio: 0.0,
            parsed: parse_sticker_text(plain_text),
        };
        let (is_st3, kind3, role3, _) = classify_photo_by_ai(Some(&plain), 0.2, "IMG_003.jpg");
        assert!(!is_st3);
        assert_eq!(kind3, PhotoKind::Whole);
        assert_eq!(role3, ROLE_WHOLE);

        // 4) 텍스트 없는 사진 -> 비-스티커 사진
        let (is_st4, _, _, _) = classify_photo_by_ai(None, 0.0, "IMG_004.jpg");
        assert!(!is_st4);
    }
}
