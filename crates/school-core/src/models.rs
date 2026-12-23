//! AI 모델(PP-OCRv5·방향/곡면 보정·의미 임베딩) 통합 탐색·점검·자동 다운로드 모듈.
//!
//! `school-server`가 단일 `models/` 디렉터리를 일관되게 탐색하고, 누락된 모델이 있으면 실행 직후 점검·다운로드한 뒤
//! 재시작 없이 즉시 ONNX 세션을 활성화한다.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const FILE_V6_SMALL_DET: &str = "pp-ocrv6_small_det.onnx";
pub const FILE_V6_MEDIUM_DET: &str = "pp-ocrv6_medium_det.onnx";
pub const FILE_V6_KOREAN_REC: &str = "korean-ppocrv6-small-rec.onnx";
pub const FILE_MOBILE_DET: &str = "pp-ocrv5_mobile_det.onnx";
pub const FILE_SERVER_DET: &str = "pp-ocrv5_server_det.onnx";
pub const FILE_KOREAN_REC: &str = "korean_pp-ocrv5_mobile_rec.onnx";
pub const FILE_KOREAN_DICT: &str = "ppocrv5_korean_dict.txt";
pub const FILE_DOC_ORI: &str = "pp-lcnet_x1_0_doc_ori.onnx";
pub const FILE_TEXTLINE_ORI: &str = "pp-lcnet_x1_0_textline_ori.onnx";
pub const FILE_UVDOC: &str = "uvdoc.onnx";
pub const FILE_EMBED_MODEL: &str = "embed_model.onnx";
pub const FILE_EMBED_TOKENIZER: &str = "embed_tokenizer.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTier {
    /// 기본 OCR 필수 3종 (~18MB): 모바일 det + 한글 rec + 사전
    RequiredOcr,
    /// 다조건 고정밀 OCR 모델 (~128MB): 서버 det + 문서방향 + 텍스트라인 방향 + UVDoc 곡면보정
    HighAccuracyOcr,
    /// 의미 유사 검색 모델 (~130MB): multilingual-e5-small INT8 ONNX + tokenizer
    Semantic,
}

impl ModelTier {
    pub fn label(&self) -> &'static str {
        match self {
            ModelTier::RequiredOcr => "필수 OCR",
            ModelTier::HighAccuracyOcr => "고정밀 다조건 OCR",
            ModelTier::Semantic => "의미유사 검색",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ModelSpec {
    pub file_name: &'static str,
    pub display_name: &'static str,
    pub tier: ModelTier,
    pub approx_mb: f32,
    pub min_bytes: u64,
    pub sha256: Option<&'static str>,
    pub urls: &'static [&'static str],
}

pub const MODEL_CATALOG: &[ModelSpec] = &[
    ModelSpec {
        file_name: FILE_V6_SMALL_DET,
        display_name: "PP-OCRv6 소형 텍스트 검출(small_det, v5 대비 2배 빠름)",
        tier: ModelTier::RequiredOcr,
        approx_mb: 9.4,
        min_bytes: 3_000_000,
        sha256: Some("d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e"),
        urls: &[
            "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/main/inference.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_KOREAN_REC,
        display_name: "PP-OCRv5 한국어 텍스트 인식(워터마크·표선 라벨 실측 1위)",
        tier: ModelTier::RequiredOcr,
        approx_mb: 12.8,
        min_bytes: 5_000_000,
        sha256: Some("2d7ed96308065a86103325d22af07a88c4d06afc009f21602a4882342c0cc054"),
        urls: &[
            "https://github.com/GreatV/oar-ocr/releases/download/v0.3.0/korean_pp-ocrv5_mobile_rec.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_KOREAN_DICT,
        display_name: "한국어 문자 사전 (11,946자, 한글 11,172음절)",
        tier: ModelTier::RequiredOcr,
        approx_mb: 0.05,
        min_bytes: 10_000,
        sha256: Some("a88071c68c01707489baa79ebe0405b7beb5cca229f4fc94cc3ef992328802d7"),
        urls: &[
            "https://github.com/GreatV/oar-ocr/releases/download/v0.3.0/ppocrv5_korean_dict.txt",
        ],
    },
    ModelSpec {
        file_name: FILE_V6_MEDIUM_DET,
        display_name: "PP-OCRv6 고정밀 텍스트 검출(medium_det, Hmean 86.2% · v5 server 대비 12.7배 빠름)",
        tier: ModelTier::HighAccuracyOcr,
        approx_mb: 59.2,
        min_bytes: 40_000_000,
        sha256: Some("eb13b44b25bb36f89528b68720af8a61d9cf381176107f465db1757b65d086e1"),
        urls: &[
            "https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_det_onnx/resolve/main/inference.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_DOC_ORI,
        display_name: "PP-LCNet 문서 회전(0/90/180/270°) 자동 판별",
        tier: ModelTier::HighAccuracyOcr,
        approx_mb: 6.7,
        min_bytes: 1_000_000,
        sha256: None,
        urls: &[
            "https://github.com/GreatV/oar-ocr/releases/download/v0.7.0/pp-lcnet_x1_0_doc_ori.onnx",
            "https://github.com/GreatV/oar-ocr/releases/download/v0.3.0/pp-lcnet_x1_0_doc_ori.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_TEXTLINE_ORI,
        display_name: "PP-LCNet 텍스트줄 방향(0/180°) 정밀 판별",
        tier: ModelTier::HighAccuracyOcr,
        approx_mb: 6.7,
        min_bytes: 1_000_000,
        sha256: None,
        urls: &[
            "https://github.com/GreatV/oar-ocr/releases/download/v0.7.0/pp-lcnet_x1_0_textline_ori.onnx",
            "https://github.com/GreatV/oar-ocr/releases/download/v0.3.0/pp-lcnet_x1_0_textline_ori.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_UVDOC,
        display_name: "UVDoc 구겨짐·원근·곡면 라벨 자동 평탄화",
        tier: ModelTier::HighAccuracyOcr,
        approx_mb: 30.0,
        min_bytes: 5_000_000,
        sha256: None,
        urls: &[
            "https://github.com/GreatV/oar-ocr/releases/download/v0.7.0/uvdoc.onnx",
            "https://github.com/GreatV/oar-ocr/releases/download/v0.3.0/uvdoc.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_EMBED_MODEL,
        display_name: "의미유사 검색 ONNX (multilingual-e5-small INT8)",
        tier: ModelTier::Semantic,
        approx_mb: 112.8,
        min_bytes: 50_000_000,
        sha256: Some("f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193"),
        urls: &[
            "https://huggingface.co/Xenova/multilingual-e5-small/resolve/main/onnx/model_quantized.onnx",
        ],
    },
    ModelSpec {
        file_name: FILE_EMBED_TOKENIZER,
        display_name: "의미유사 검색 토크나이저",
        tier: ModelTier::Semantic,
        approx_mb: 16.3,
        min_bytes: 1_000_000,
        sha256: Some("0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39"),
        urls: &[
            "https://huggingface.co/Xenova/multilingual-e5-small/resolve/main/tokenizer.json",
        ],
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadScope {
    /// 기본 OCR 필수 3종 (~18MB)
    RequiredOnly,
    /// 기본 OCR + 다조건 고정밀 OCR 모델 (~145MB)
    HighAccuracyOcr,
    /// 전체 (기본 + 고정밀 OCR + 의미유사 검색 모델, ~275MB)
    All,
}

impl DownloadScope {
    pub fn includes(&self, tier: ModelTier) -> bool {
        match self {
            DownloadScope::RequiredOnly => tier == ModelTier::RequiredOcr,
            DownloadScope::HighAccuracyOcr => {
                matches!(tier, ModelTier::RequiredOcr | ModelTier::HighAccuracyOcr)
            }
            DownloadScope::All => true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelFileState {
    pub file_name: &'static str,
    pub display_name: &'static str,
    pub tier: ModelTier,
    pub approx_mb: f32,
    pub present: bool,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ModelsInspection {
    pub dir: PathBuf,
    pub files: Vec<ModelFileState>,
}

impl ModelsInspection {
    pub fn missing_for(&self, scope: DownloadScope) -> Vec<&ModelFileState> {
        self.files
            .iter()
            .filter(|f| scope.includes(f.tier) && !f.present)
            .collect()
    }

    pub fn required_ready(&self) -> bool {
        // det는 v6(medium/small) 또는 v5(server/mobile), rec는 v6 또는 v5 중 하나라도 있으면 OCR 가능
        let has_det = self.files.iter().any(|f| {
            matches!(f.file_name, FILE_V6_MEDIUM_DET | FILE_V6_SMALL_DET) && f.present
        }) || file_meets_min(&self.dir.join(FILE_SERVER_DET), 50_000_000)
            || file_meets_min(&self.dir.join(FILE_MOBILE_DET), 1_000_000);
        let has_rec = self
            .files
            .iter()
            .any(|f| f.file_name == FILE_KOREAN_REC && f.present)
            || file_meets_min(&self.dir.join(FILE_V6_KOREAN_REC), 10_000_000);
        let has_dict = self
            .files
            .iter()
            .any(|f| f.file_name == FILE_KOREAN_DICT && f.present);
        has_det && has_rec && has_dict
    }

    pub fn high_accuracy_ready(&self) -> bool {
        self.required_ready()
            && self
                .files
                .iter()
                .filter(|f| f.tier == ModelTier::HighAccuracyOcr)
                .all(|f| f.present)
    }

    pub fn semantic_ready(&self) -> bool {
        self.files
            .iter()
            .filter(|f| f.tier == ModelTier::Semantic)
            .all(|f| f.present)
    }

    pub fn missing_mb(&self, scope: DownloadScope) -> f32 {
        self.missing_for(scope).iter().map(|f| f.approx_mb).sum()
    }

    pub fn summary_line(&self) -> String {
        let req_miss = self.missing_for(DownloadScope::RequiredOnly).len();
        let hi_miss = self
            .files
            .iter()
            .filter(|f| f.tier == ModelTier::HighAccuracyOcr && !f.present)
            .count();
        let sem_miss = self
            .files
            .iter()
            .filter(|f| f.tier == ModelTier::Semantic && !f.present)
            .count();

        if !self.required_ready() {
            format!(
                "⚠️ 필수 OCR 모델 {req_miss}개 누락 (경로: {}) — [모델 다운로드]를 눌러 미리 받아주세요.",
                self.dir.display()
            )
        } else if hi_miss > 0 {
            format!(
                "⚡ 기본 OCR 준비됨 · 고정밀 다조건 모델 {hi_miss}개 미설치 (의미검색 {}) — 경로: {}",
                if sem_miss == 0 { "설치됨" } else { "미설치" },
                self.dir.display()
            )
        } else if sem_miss > 0 {
            format!(
                "✅ 고정밀 다조건 OCR 모델 전체 준비됨 · 의미검색 모델 미설치 — 경로: {}",
                self.dir.display()
            )
        } else {
            format!(
                "✅ 모든 AI 모델 준비 완료 (고정밀 OCR + 방향/곡면 보정 + 의미검색) — 경로: {}",
                self.dir.display()
            )
        }
    }

    pub fn detail_text(&self) -> String {
        let mut lines = vec![format!("모델 폴더: {}", self.dir.display())];
        for f in &self.files {
            let mark = if f.present { "✅" } else { "❌" };
            let sz = if f.present {
                format!("{:.1}MB", f.bytes as f64 / (1024.0 * 1024.0))
            } else {
                format!("약 {:.1}MB 필요", f.approx_mb)
            };
            lines.push(format!(
                "{mark} [{}] {} ({}) — {sz}",
                f.tier.label(),
                f.display_name,
                f.file_name
            ));
        }
        lines.join("\n")
    }
}

fn is_cargo_target_dir(dir: &Path) -> bool {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let parent_name = dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    (name == "debug" || name == "release") && parent_name == "target"
        || (name == "deps" && (parent_name == "debug" || parent_name == "release"))
}

fn has_any_valid_ocr_model(dir: &Path) -> bool {
    let has_det = file_meets_min(&dir.join(FILE_V6_MEDIUM_DET), 40_000_000)
        || file_meets_min(&dir.join(FILE_V6_SMALL_DET), 3_000_000)
        || file_meets_min(&dir.join(FILE_SERVER_DET), 50_000_000)
        || file_meets_min(&dir.join(FILE_MOBILE_DET), 1_000_000);
    let has_rec = file_meets_min(&dir.join(FILE_V6_KOREAN_REC), 10_000_000)
        || file_meets_min(&dir.join(FILE_KOREAN_REC), 5_000_000);
    let has_dict = file_meets_min(&dir.join(FILE_KOREAN_DICT), 10_000);
    has_det && has_rec && has_dict
}

fn has_any_model_file(dir: &Path) -> bool {
    MODEL_CATALOG
        .iter()
        .any(|s| file_meets_min(&dir.join(s.file_name), s.min_bytes))
}

fn file_meets_min(path: &Path, min_bytes: u64) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() >= min_bytes)
        .unwrap_or(false)
}

fn is_dir_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write_probe_{}.tmp", std::process::id()));
    if std::fs::write(&probe, b"ok").is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn fallback_localappdata_models_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|s| !s.is_empty())
        .map(|base| PathBuf::from(base).join("school-assets").join("models"))
}

/// OCR·의미검색 공용 `models/` 디렉터리 탐색.
///
/// 우선순위:
/// 1. `SCHOOL_MODELS_DIR` 환경변수
/// 2. 실행 파일 옆 `models/` (모델이 이미 있는 경우)
/// 3. Cargo 개발 실행(`target/{debug,release}`)일 때 워크스페이스 루트 `models/` (모델이 있는 경우)
/// 4. 현재 작업 디렉터리 `./models` (모델이 있는 경우)
/// 5. `%LOCALAPPDATA%\school-assets\models` (모델이 있는 경우)
/// 6. 기본 저장 위치: 실행 파일 옆 `models/` (쓰기 불가 시 `%LOCALAPPDATA%\school-assets\models`)
pub fn resolve_models_dir() -> PathBuf {
    if let Ok(env) = std::env::var("SCHOOL_MODELS_DIR") {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    if let Some(ref ed) = exe_dir {
        candidates.push(ed.join("models"));
        if is_cargo_target_dir(ed) {
            if let Some(root) = ed.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("models"));
            }
            if let Some(root3) = ed.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
                candidates.push(root3.join("models"));
            }
        }
    }
    candidates.push(PathBuf::from("models"));
    if let Some(local) = fallback_localappdata_models_dir() {
        candidates.push(local);
    }

    // 1차: 완전한 OCR 3종이 있는 폴더 우선
    for c in &candidates {
        if has_any_valid_ocr_model(c) {
            return c.clone();
        }
    }
    // 2차: 일부 모델이라도 존재하는 폴더
    for c in &candidates {
        if has_any_model_file(c) {
            return c.clone();
        }
    }
    // 3차: 기본 다운로드/저장 대상 (exe 옆 models/ 우선, 읽기 전용 경로면 LOCALAPPDATA)
    if let Some(ed) = exe_dir {
        let exe_models = ed.join("models");
        if is_dir_writable(&exe_models) {
            return exe_models;
        }
    }
    if let Some(local) = fallback_localappdata_models_dir() {
        return local;
    }
    PathBuf::from("models")
}

/// 지정한 `models/` 폴더의 모델 구비 상태를 빠르게 점검한다 (파일 존재 + 최소 크기 기준).
pub fn inspect_models_in(dir: &Path) -> ModelsInspection {
    let files = MODEL_CATALOG
        .iter()
        .map(|spec| {
            let p = dir.join(spec.file_name);
            let bytes = std::fs::metadata(&p)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .unwrap_or(0);
            let present = bytes >= spec.min_bytes;
            ModelFileState {
                file_name: spec.file_name,
                display_name: spec.display_name,
                tier: spec.tier,
                approx_mb: spec.approx_mb,
                present,
                bytes,
            }
        })
        .collect();
    ModelsInspection {
        dir: dir.to_path_buf(),
        files,
    }
}

/// 기본 탐색 경로의 `models/` 상태를 점검한다.
pub fn inspect_models() -> ModelsInspection {
    let dir = resolve_models_dir();
    inspect_models_in(&dir)
}

/// 디렉터리 내 모든 활성 모델 파일의 (파일명, 크기, 수정시각) 지문 문자열.
/// `OCR_CACHE` / `EMBED_CACHE`가 새 모델 추가나 교체를 즉시 감지하는 데 사용한다.
pub fn models_fingerprint(dir: &Path) -> String {
    let mut parts = Vec::new();
    for spec in MODEL_CATALOG {
        let p = dir.join(spec.file_name);
        if let Ok(meta) = std::fs::metadata(&p) {
            if meta.is_file() && meta.len() >= spec.min_bytes {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                parts.push(format!("{}:{}:{mtime}", spec.file_name, meta.len()));
            }
        }
    }
    parts.join("|")
}

/// 파일의 SHA-256 hex 문자열(소문자)을 스트리밍 계산한다.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

/// 바이트 슬라이스의 SHA-256 hex 문자열(소문자).
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn looks_like_html_error_page(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 256];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
    let trimmed = head.trim_start();
    trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<?xml") && trimmed.contains("<error>")
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub file_index: usize,
    pub total_files: usize,
    pub file_name: String,
    pub display_name: String,
    pub downloaded_bytes: u64,
    pub expected_bytes: u64,
    pub overall_ratio: f32,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct DownloadReport {
    pub dir: PathBuf,
    pub downloaded: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub cancelled: bool,
}

fn download_one_url_with_curl(
    url: &str,
    part_path: &Path,
    cancel: &AtomicBool,
    mut on_bytes: impl FnMut(u64),
) -> Result<(), String> {
    let mut cmd = Command::new("curl.exe");
    #[cfg(not(windows))]
    {
        cmd = Command::new("curl");
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args([
        "--location",
        "--fail",
        "--silent",
        "--show-error",
        "--retry",
        "2",
        "--retry-delay",
        "2",
        "--connect-timeout",
        "15",
        "--continue-at",
        "-",
        "--output",
    ])
    .arg(part_path)
    .arg(url)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("curl 실행 실패 (인터넷/도구 확인 필요): {e}"))?;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("사용자가 다운로드를 취소했습니다.".into());
        }
        let cur_bytes = std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
        on_bytes(cur_bytes);
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    let final_bytes = std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
                    on_bytes(final_bytes);
                    return Ok(());
                }
                let mut err_buf = String::new();
                if let Some(mut se) = child.stderr.take() {
                    let _ = se.read_to_string(&mut err_buf);
                }
                let msg = err_buf.trim();
                return Err(if msg.is_empty() {
                    format!("HTTP 다운로드 실패 (종료 코드 {:?})", status.code())
                } else {
                    format!("다운로드 실패: {msg}")
                });
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("다운로드 상태 확인 실패: {e}"));
            }
        }
    }
}

/// 지정 범위(`DownloadScope`)에서 누락된 모델 파일들을 `dir`로 내려받고 SHA-256 무결성을 검증한다.
/// - 기존 파일이 이미 정상이면 건너뛴다.
/// - 일부 선택 모델이 학교 방화벽 등으로 실패해도 나머지 성공한 모델은 보존해 즉시 활성화할 수 있다.
pub fn download_missing_models<F>(
    dir: &Path,
    scope: DownloadScope,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<DownloadReport, String>
where
    F: FnMut(DownloadProgress),
{
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("모델 폴더 생성 실패 ({}): {e}", dir.display()))?;

    let mut report = DownloadReport {
        dir: dir.to_path_buf(),
        ..Default::default()
    };

    let targets: Vec<&ModelSpec> = MODEL_CATALOG
        .iter()
        .filter(|s| scope.includes(s.tier))
        .collect();
    let total_files = targets.len().max(1);

    for (idx, spec) in targets.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let dest = dir.join(spec.file_name);
        let expected_bytes = (spec.approx_mb * 1024.0 * 1024.0) as u64;

        // 이미 존재하고 정상 크기/해시이면 건너뛰기
        if file_meets_min(&dest, spec.min_bytes) {
            let hash_ok = match spec.sha256 {
                Some(expected) => sha256_file(&dest)
                    .map(|h| h.eq_ignore_ascii_case(expected))
                    .unwrap_or(false),
                None => !looks_like_html_error_page(&dest),
            };
            if hash_ok {
                report.skipped.push(spec.file_name.to_string());
                on_progress(DownloadProgress {
                    file_index: idx + 1,
                    total_files,
                    file_name: spec.file_name.to_string(),
                    display_name: spec.display_name.to_string(),
                    downloaded_bytes: expected_bytes,
                    expected_bytes,
                    overall_ratio: (idx + 1) as f32 / total_files as f32,
                    message: format!(
                        "[{}/{}] 이미 설치됨: {}",
                        idx + 1,
                        total_files,
                        spec.display_name
                    ),
                });
                continue;
            }
        }

        let part_path = dir.join(format!("{}.part", spec.file_name));
        let mut last_err = String::from("다운로드 URL이 없습니다.");
        let mut succeeded = false;

        for (u_idx, url) in spec.urls.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            if u_idx > 0 {
                // 다른 미러 URL 재시도 시 이전 부분 파일 제거
                let _ = std::fs::remove_file(&part_path);
            }
            let res = download_one_url_with_curl(url, &part_path, cancel, |cur_bytes| {
                let file_ratio = if expected_bytes > 0 {
                    (cur_bytes as f32 / expected_bytes as f32).clamp(0.0, 0.99)
                } else {
                    0.0
                };
                let overall = (idx as f32 + file_ratio) / total_files as f32;
                let mb_now = cur_bytes as f64 / (1024.0 * 1024.0);
                on_progress(DownloadProgress {
                    file_index: idx + 1,
                    total_files,
                    file_name: spec.file_name.to_string(),
                    display_name: spec.display_name.to_string(),
                    downloaded_bytes: cur_bytes,
                    expected_bytes,
                    overall_ratio: overall,
                    message: format!(
                        "[{}/{}] {} 다운로드 중… ({:.1} / {:.1} MB)",
                        idx + 1,
                        total_files,
                        spec.display_name,
                        mb_now,
                        spec.approx_mb
                    ),
                });
            });

            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }

            match res {
                Ok(()) => {
                    // 무결성 검증 (최소 크기 + HTML 차단 + SHA-256)
                    let actual_len = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
                    if actual_len < spec.min_bytes {
                        let _ = std::fs::remove_file(&part_path);
                        last_err = format!(
                            "다운로드 파일 크기가 비정상적으로 작습니다 ({actual_len} bytes)"
                        );
                        continue;
                    }
                    if looks_like_html_error_page(&part_path) {
                        let _ = std::fs::remove_file(&part_path);
                        last_err = "네트워크 인증/차단 페이지(HTML)가 반환되었습니다.".into();
                        continue;
                    }
                    if let Some(expected_sha) = spec.sha256 {
                        match sha256_file(&part_path) {
                            Ok(got) if got.eq_ignore_ascii_case(expected_sha) => {}
                            Ok(got) => {
                                let _ = std::fs::remove_file(&part_path);
                                last_err = format!(
                                    "SHA-256 무결성 불일치 (기대: {}, 실제: {})",
                                    &expected_sha[..12],
                                    &got[..12.min(got.len())]
                                );
                                continue;
                            }
                            Err(e) => {
                                let _ = std::fs::remove_file(&part_path);
                                last_err = format!("SHA-256 계산 실패: {e}");
                                continue;
                            }
                        }
                    }

                    // Windows 파일 잠금(os error 32) 방지를 위해 기존 ONNX 캐시 해제 후 교체
                    crate::batch::invalidate_ocr_cache();
                    crate::semantic::invalidate_semantic_cache();
                    if dest.exists() {
                        let _ = std::fs::remove_file(&dest);
                    }
                    if let Err(e) = std::fs::rename(&part_path, &dest) {
                        let _ = std::fs::remove_file(&part_path);
                        last_err = format!("모델 파일 배치 실패: {e}");
                        continue;
                    }
                    succeeded = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    // resume 실패(416 등) 가능성에 대비해 다음 재시도 전 part 정리
                    if u_idx + 1 < spec.urls.len() {
                        let _ = std::fs::remove_file(&part_path);
                    }
                }
            }
        }

        if report.cancelled {
            break;
        }
        if succeeded {
            report.downloaded.push(spec.file_name.to_string());
            on_progress(DownloadProgress {
                file_index: idx + 1,
                total_files,
                file_name: spec.file_name.to_string(),
                display_name: spec.display_name.to_string(),
                downloaded_bytes: expected_bytes,
                expected_bytes,
                overall_ratio: (idx + 1) as f32 / total_files as f32,
                message: format!(
                    "[{}/{}] 완료: {}",
                    idx + 1,
                    total_files,
                    spec.display_name
                ),
            });
        } else {
            report.failed.push((spec.file_name.to_string(), last_err));
        }
    }

    // 다운로드 종료 후 ONNX 세션 캐시 갱신
    crate::batch::invalidate_ocr_cache();
    crate::semantic::invalidate_semantic_cache();

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_bytes_matches_known_vector() {
        assert_eq!(
            sha256_bytes(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn inspect_empty_dir_reports_missing_required() {
        let tmp = std::env::temp_dir().join(format!("school_models_empty_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let insp = inspect_models_in(&tmp);
        assert!(!insp.required_ready());
        assert_eq!(insp.missing_for(DownloadScope::RequiredOnly).len(), 3);
        assert!(insp.summary_line().contains("누락"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
