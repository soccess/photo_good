//! 초경량 CPU 의미 유사 검색 엔진 (예: "책상" 검색 시 "탁자", "테이블", "작업대" 동시 노출).
//!
//! 2단계 하이브리드 구조:
//! 1. **CPU ONNX 신경망 임베딩 (선택 모델)**: `models/embed_model.onnx` + `models/embed_tokenizer.json`
//!    (권장: `Xenova/multilingual-e5-small` INT8 양자화, 약 113MB, `scripts/download_models.ps1 -WithEmbed`).
//!    `oar-ocr`이 이미 사용하는 동일 `ort` + `tokenizers` 런타임(정적 링크, DLL 불필요)을 공유한다.
//!    distinct 품명 벡터는 SQLite(`semantic_embeddings`)에 영속 캐시하므로 재기동 시 재계산이 없고,
//!    검색 쿼리 1회 인코딩은 CPU에서 ~5~15ms 수준이다.
//! 2. **내장 한국어 학교 물품 유의어/개념 사전 (항상 활성, 0MB)**:
//!    ONNX 모델 파일이 없어도 "책상↔탁자↔테이블↔교탁↔작업대", "의자↔걸상↔스툴",
//!    "냉장고↔냉장냉동겸용장치", "청소기↔진공청소기" 등 현장 핵심 유의어 검색이 즉시 동작한다.

use crate::match_engine::normalize;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokenizers::Tokenizer;

pub const EMBED_MODEL_FILE: &str = "embed_model.onnx";
pub const EMBED_TOKENIZER_FILE: &str = "embed_tokenizer.json";
pub const EMBED_MODEL_TAG: &str = "multilingual-e5-small-int8-v1";

/// 학교 물품 현장 유의어/개념 그룹.
/// 같은 그룹 내 단어들은 서로 의미 유사 관계로 묶인다.
/// (1차 동의어 그룹: 높은 가중치 0.78)
const PRIMARY_CONCEPT_GROUPS: &[&[&str]] = &[
    &["책상", "탁자", "테이블", "교탁", "작업대", "실습대", "책걸상", "좌탁", "원탁", "식탁", "회의탁"],
    &["의자", "걸상", "스툴", "좌석", "벤치", "소파", "쇼파", "안락의자", "회전의자", "책걸상", "체어"],
    &["칠판", "화이트보드", "전자칠판", "흑판", "보드", "게시판", "메모판", "분필칠판", "알림판"],
    &["컴퓨터", "pc", "피씨", "데스크톱", "데스크탑", "워크스테이션", "노트북", "랩톱", "태블릿", "아이패드", "크롬북", "전산기"],
    &["모니터", "디스플레이", "tv", "텔레비전", "티비", "스마트tv", "영상장치", "액정"],
    &["프린터", "복합기", "복사기", "스캐너", "인쇄기", "플로터", "레이저프린터", "잉크젯"],
    &["프로젝터", "빔프로젝터", "빔", "영사기", "투사기", "스크린", "영사스크린"],
    &["냉장고", "냉동고", "냉장냉동겸용장치", "김치냉장고", "제빙기", "쇼케이스", "냉장", "보냉고"],
    &["에어컨", "냉난방기", "냉방기", "난방기", "히터", "온풍기", "라디에이터", "선풍기", "서큘레이터", "환풍기"],
    &["공기청정기", "청정기", "제습기", "가습기", "살균기", "공조기"],
    &["청소기", "진공청소기", "로봇청소기", "물걸레청소기", "고압세척기", "송풍기", "세척기"],
    &["캐비닛", "캐비넷", "사물함", "보관함", "수납장", "서랍장", "책장", "선반", "진열장", "장식장", "신발장", "옷장", "락커", "로커", "철제장", "문서함", "교구장", "비품장"],
    &["카메라", "캠코더", "사진기", "디지털카메라", "웹캠", "삼각대", "촬영기", "비디오카메라"],
    &["마이크", "스피커", "앰프", "믹서", "음향기기", "오디오", "확성기", "메가폰", "헤드셋", "헤드폰", "이어폰"],
    &["예취기", "제초기", "잔디깎기", "잔디깎이", "전정기", "전지가위", "전기톱", "엔진톱", "체인톱"],
    &["드릴", "전동드릴", "드라이버", "전동드라이버", "임팩트", "그라인더", "절단기", "용접기", "콤프레셔", "컴프레서", "에어컴프레서", "공구함"],
    &["전자레인지", "전자렌지", "오븐", "전기오븐", "인덕션", "가스레인지", "하이라이트", "조리기"],
    &["커피머신", "에스프레소", "원두커피", "그라인더", "정수기", "온수기", "전기포트", "주전자", "밥솥", "믹서기", "블렌더", "식기세척기", "소독기", "자외선소독기"],
    &["세탁기", "건조기", "탈수기", "다리미", "스팀다리미", "의류관리기", "스타일러"],
    &["피아노", "디지털피아노", "전자피아노", "전자키보드", "신디사이저", "오르간", "실로폰", "마림바", "기타", "드럼", "장구", "북", "악기"],
    &["재봉틀", "미싱", "오버록", "재봉기", "자수기"],
    &["매트", "매트리스", "체육매트", "요가매트", "쿠션", "뜀틀", "평균대", "농구대", "탁구대", "런닝머신", "트레드밀", "사이클", "운동기구"],
    &["현미경", "망원경", "저울", "전자저울", "온도계", "습도계", "오실로스코프", "멀티미터", "측정기", "실험기구"],
    &["휠체어", "보행기", "워커", "기립기", "재활기구", "침대", "병원침대", "간이침대", "들것", "안마의자"],
    &["파쇄기", "문서세단기", "세단기", "코팅기", "라미네이터", "제본기", "재단기", "천공기", "라벨프린터"],
    &["공유기", "라우터", "스위치", "허브", "무선ap", "네트워크장비", "nas", "서버", "랙"],
    &["소화기", "제세동기", "aed", "심장충격기", "구급함", "비상벨", "감지기"],
    &["수레", "카트", "대차", "핸드카트", "운반차", "트럭", "사다리", "작업발판", "이동대"],
    &["전화기", "팩스", "인터폰", "무전기", "교환기"],
    &["시계", "벽시계", "타이머", "스톱워치", "초시계"],
    &["가마", "도예가마", "전기가마", "물레", "도예물레", "토련기"],
];

struct OnnxEmbedderInner {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    has_token_type_ids: bool,
    query_prefix: String,
    passage_prefix: String,
    /// 최근 검색 쿼리 벡터 소규모 캐시 (타이핑 디바운스·페이징 재사용)
    query_cache: Mutex<HashMap<String, Vec<f32>>>,
}

type SharedEmbedder = Result<Arc<OnnxEmbedderInner>, String>;
static EMBED_CACHE: Mutex<Option<(PathBuf, String, SharedEmbedder)>> = Mutex::new(None);
static SEMANTIC_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 의미 임베딩 ONNX 캐시를 비우고 에포크를 증가시킨다 (모델 다운로드 후 재시작 없이 즉시 활성화).
pub fn invalidate_semantic_cache() {
    if let Ok(mut guard) = EMBED_CACHE.lock() {
        *guard = None;
    }
    SEMANTIC_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

pub fn semantic_epoch() -> u64 {
    SEMANTIC_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// ONNX 의미 임베딩 엔진 핸들.
#[derive(Clone)]
pub struct SemanticEngine {
    pub models_dir: PathBuf,
}

impl SemanticEngine {
    pub fn new(models_dir: PathBuf) -> Self {
        SemanticEngine { models_dir }
    }

    /// 모델 디렉터리 탐색: 통합 `models::resolve_models_dir()` 사용.
    pub fn default_dir() -> PathBuf {
        crate::models::resolve_models_dir()
    }

    pub fn is_onnx_available(&self) -> bool {
        self.models_dir.join(EMBED_MODEL_FILE).exists()
            && self.models_dir.join(EMBED_TOKENIZER_FILE).exists()
    }

    pub fn mode_label(&self) -> &'static str {
        if self.is_onnx_available() && self.shared().is_ok() {
            "ONNX 의미임베딩(CPU) + 유의어"
        } else {
            "내장 유의어 사전"
        }
    }

    pub fn status_note(&self) -> String {
        if !self.is_onnx_available() {
            return format!(
                "내장 한국어 유의어 사전 활성 (초경량 CPU 의미임베딩 ONNX 모델 미설치: {} — scripts/download_models.ps1 -WithEmbed 로 설치 가능)",
                self.models_dir.display()
            );
        }
        match self.shared() {
            Ok(_) => format!(
                "초경량 CPU 의미임베딩 ONNX(multilingual-e5-small INT8) + 유의어 활성 — 모델: {}",
                self.models_dir.display()
            ),
            Err(e) => format!(
                "의미임베딩 ONNX 모델 로드 실패 ({}) — 내장 유의어 사전으로 폴백: {}",
                self.models_dir.display(),
                e
            ),
        }
    }

    fn shared(&self) -> SharedEmbedder {
        let fp = crate::models::models_fingerprint(&self.models_dir);
        {
            let guard = EMBED_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((dir, cached_fp, cached)) = &*guard {
                if *dir == self.models_dir && *cached_fp == fp && cached.is_ok() {
                    return cached.clone();
                }
            }
        }
        // 모델 로딩 중에는 전역 캐시 락을 점유하지 않는다.
        let built = self.load_onnx();
        // 성공한 세션만 캐시해 모델 파일이 나중에 추가되었을 때 재시도할 수 있게 한다.
        if built.is_ok() {
            let mut guard = EMBED_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some((self.models_dir.clone(), fp, built.clone()));
        }
        built
    }

    fn load_onnx(&self) -> SharedEmbedder {
        let model_path = self.models_dir.join(EMBED_MODEL_FILE);
        let tok_path = self.models_dir.join(EMBED_TOKENIZER_FILE);
        if !model_path.exists() || !tok_path.exists() {
            return Err("모델 또는 토크나이저 파일이 없습니다.".into());
        }
        // oar-ocr과 프로세스 공용 ONNX Runtime Environment를 공유한다.
        let env = oar_ocr::core::inference::initialize_ort_environment()
            .map_err(|e| format!("ORT 환경 초기화 실패: {e}"))?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(2);
        let session = Session::builder(&env)
            .map_err(|e| format!("세션 빌더 실패: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format!("최적화 레벨 설정 실패: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| format!("스레드 설정 실패: {e}"))?
            .commit_from_file(&model_path)
            .map_err(|e| format!("ONNX 로드 실패: {e}"))?;

        let has_token_type_ids = session
            .inputs()
            .iter()
            .any(|i| i.name() == "token_type_ids");

        let tokenizer = Tokenizer::from_file(&tok_path)
            .map_err(|e| format!("토크나이저 로드 실패: {e}"))?;

        Ok(Arc::new(OnnxEmbedderInner {
            session: Mutex::new(session),
            tokenizer,
            has_token_type_ids,
            query_prefix: "query: ".to_string(),
            passage_prefix: "passage: ".to_string(),
            query_cache: Mutex::new(HashMap::new()),
        }))
    }

    /// 검색 쿼리 1건을 L2 정규화 임베딩 벡터로 변환한다 (캐시 포함).
    pub fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        if !self.is_onnx_available() {
            return None;
        }
        let inner = self.shared().ok()?;
        let key = query.trim().to_string();
        if key.is_empty() {
            return None;
        }
        {
            let cache = inner.query_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(v) = cache.get(&key) {
                return Some(v.clone());
            }
        }
        let prefixed = format!("{}{}", inner.query_prefix, key);
        let mut vecs = encode_batch(&inner, &[prefixed]).ok()?;
        let vec = vecs.pop()?;
        {
            let mut cache = inner.query_cache.lock().unwrap_or_else(|p| p.into_inner());
            if cache.len() > 256 {
                cache.clear();
            }
            cache.insert(key, vec.clone());
        }
        Some(vec)
    }

    /// 품명 목록을 배치(32건 단위)로 L2 정규화 임베딩한다.
    pub fn embed_passages(&self, items: &[String]) -> Option<Vec<Vec<f32>>> {
        if !self.is_onnx_available() || items.is_empty() {
            return None;
        }
        let inner = self.shared().ok()?;
        let mut all = Vec::with_capacity(items.len());
        for chunk in items.chunks(32) {
            let prefixed: Vec<String> = chunk
                .iter()
                .map(|s| format!("{}{}", inner.passage_prefix, s.trim()))
                .collect();
            let vecs = encode_batch(&inner, &prefixed).ok()?;
            all.extend(vecs);
        }
        Some(all)
    }
}

fn encode_batch(inner: &OnnxEmbedderInner, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let encodings = inner
        .tokenizer
        .encode_batch(texts.to_vec(), true)
        .map_err(|e| format!("토크나이즈 실패: {e}"))?;

    let batch_size = encodings.len();
    let max_len = encodings
        .iter()
        .map(|e| e.get_ids().len())
        .max()
        .unwrap_or(1)
        .clamp(1, 64);

    let mut input_ids = vec![0i64; batch_size * max_len];
    let mut attention_mask = vec![0i64; batch_size * max_len];
    let mut token_type_ids = vec![0i64; batch_size * max_len];

    for (b, enc) in encodings.iter().enumerate() {
        let ids = enc.get_ids();
        let mask = enc.get_attention_mask();
        let types = enc.get_type_ids();
        let len = ids.len().min(max_len);
        let row = b * max_len;
        for i in 0..len {
            input_ids[row + i] = ids[i] as i64;
            attention_mask[row + i] = mask[i] as i64;
            if i < types.len() {
                token_type_ids[row + i] = types[i] as i64;
            }
        }
    }

    let t_ids = Tensor::from_array(([batch_size, max_len], input_ids))
        .map_err(|e| format!("input_ids 텐서 오류: {e}"))?;
    let t_mask = Tensor::from_array(([batch_size, max_len], attention_mask.clone()))
        .map_err(|e| format!("attention_mask 텐서 오류: {e}"))?;

    let mut session = inner.session.lock().unwrap_or_else(|p| p.into_inner());
    let outputs = if inner.has_token_type_ids {
        let t_types = Tensor::from_array(([batch_size, max_len], token_type_ids))
            .map_err(|e| format!("token_type_ids 텐서 오류: {e}"))?;
        session
            .run(ort::inputs![
                "input_ids" => t_ids,
                "attention_mask" => t_mask,
                "token_type_ids" => t_types
            ])
            .map_err(|e| format!("ONNX 추론 실패: {e}"))?
    } else {
        session
            .run(ort::inputs![
                "input_ids" => t_ids,
                "attention_mask" => t_mask
            ])
            .map_err(|e| format!("ONNX 추론 실패: {e}"))?
    };

    let (shape, data) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("출력 텐서 추출 실패: {e}"))?;

    let mut results = Vec::with_capacity(batch_size);
    if shape.len() == 3 {
        // [batch, seq_len, hidden_dim] -> attention_mask 기반 mean pooling + L2 정규화
        let seq_len = shape[1] as usize;
        let dim = shape[2] as usize;
        for b in 0..batch_size {
            let mut pooled = vec![0.0f32; dim];
            let mut weight_sum = 0.0f32;
            for t in 0..seq_len.min(max_len) {
                let m = attention_mask[b * max_len + t] as f32;
                if m <= 0.0 {
                    continue;
                }
                weight_sum += m;
                let base = (b * seq_len + t) * dim;
                for d in 0..dim {
                    pooled[d] += data[base + d] * m;
                }
            }
            if weight_sum > 0.0 {
                for v in &mut pooled {
                    *v /= weight_sum;
                }
            }
            l2_normalize(&mut pooled);
            results.push(pooled);
        }
    } else if shape.len() == 2 {
        // [batch, hidden_dim] 이미 풀링된 출력
        let dim = shape[1] as usize;
        for b in 0..batch_size {
            let mut v = data[b * dim..(b + 1) * dim].to_vec();
            l2_normalize(&mut v);
            results.push(v);
        }
    } else {
        return Err(format!("지원하지 않는 임베딩 출력 차원: {shape:?}"));
    }
    Ok(results)
}

fn l2_normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-12 {
        for x in v {
            *x /= norm;
        }
    }
}

/// L2 정규화된 두 벡터의 코사인 유사도 (내적).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// f32 벡터 <-> 리틀엔디안 바이트 (SQLite BLOB 영속 캐시용).
pub fn embedding_to_bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

pub fn bytes_to_embedding(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// multilingual-e5-small 코사인 유사도를 연관 점수(0.0~0.92)로 보정한다.
/// E5 계열은 무관한 쌍도 ~0.70~0.76이 나올 수 있어 0.80 이상만 의미 유사로 채택한다.
pub fn calibrate_e5_cosine(cos: f32) -> f64 {
    if cos < 0.80 {
        return 0.0;
    }
    let scaled = ((cos - 0.80) / 0.16).clamp(0.0, 1.0) as f64;
    0.50 + scaled * 0.40
}

/// 행정 물품명에서 오탐 위험이 큰 다의어·2글자 영문 약어("기타"→기타비품, "보드"→키보드, "북"→노트북, "pc"→WPC, "tv"→CCTV 등)는
/// 부분일치를 금지하고 완전 일치일 때만 허용한다.
fn is_exact_only_term(tn: &str) -> bool {
    matches!(tn, "기타" | "보드" | "북" | "빔" | "랙" | "pc" | "tv")
}

fn term_matches(hay_norm: &str, term_norm: &str) -> bool {
    if term_norm.is_empty() {
        return false;
    }
    if hay_norm == term_norm {
        return true;
    }
    if is_exact_only_term(term_norm) {
        return false;
    }
    term_norm.chars().count() >= 2 && hay_norm.contains(term_norm)
}

/// 내장 한국어 학교 물품 유의어 사전 기반 의미 유사도 (0.0~0.80).
/// 예: "책상" <-> "탁자"/"회의용탁자"/"테이블"/"작업대"/"교탁"
pub fn thesaurus_score(q_norm: &str, name_norm: &str, spec_norms: &[String]) -> f64 {
    if q_norm.is_empty() || name_norm.is_empty() || q_norm == name_norm {
        return 0.0;
    }
    let mut best = 0.0f64;
    for group in PRIMARY_CONCEPT_GROUPS {
        // 가장 긴 일치 용어를 선택해 "안락의자" -> "안락의자"(O), "의자"(X)로 매칭한다.
        let q_matched_norm = group
            .iter()
            .map(|&t| normalize(t))
            .filter(|tn| term_matches(q_norm, tn))
            .max_by_key(|tn| tn.chars().count());
        let Some(q_term_norm) = q_matched_norm else {
            continue;
        };

        // 품명이 같은 개념 그룹의 다른 용어(또는 복합어 쿼리의 상위어)를 포함하는지 확인
        for &cand_term in *group {
            let cn = normalize(cand_term);
            if cn.is_empty() || cn == q_norm {
                continue;
            }
            if cn == q_term_norm && q_norm == q_term_norm {
                continue;
            }
            if name_norm == cn
                || (!is_exact_only_term(&cn)
                    && cn.chars().count() >= 2
                    && name_norm.ends_with(&cn))
            {
                best = best.max(0.80);
            } else if term_matches(name_norm, &cn) {
                best = best.max(0.76);
            } else {
                for sp in spec_norms {
                    if term_matches(sp, &cn) {
                        best = best.max(0.64);
                    }
                }
            }
        }
    }
    best
}

pub fn default_semantic_engine() -> SemanticEngine {
    SemanticEngine::new(SemanticEngine::default_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thesaurus_matches_desk_and_table() {
        let s1 = thesaurus_score(&normalize("책상"), &normalize("탁자"), &[]);
        assert!(s1 >= 0.75, "책상-탁자={s1}");
        let s2 = thesaurus_score(&normalize("책상"), &normalize("회의용 테이블"), &[]);
        assert!(s2 >= 0.75, "책상-회의용테이블={s2}");
        let s3 = thesaurus_score(&normalize("사무용책상"), &normalize("접이식탁자"), &[]);
        assert!(s3 >= 0.75, "사무용책상-접이식탁자={s3}");
        let s4 = thesaurus_score(&normalize("냉장고"), &normalize("냉장냉동겸용장치"), &[]);
        assert!(s4 >= 0.75, "냉장고-냉장냉동겸용장치={s4}");
        let s5 = thesaurus_score(&normalize("책상"), &normalize("냉장고"), &[]);
        assert_eq!(s5, 0.0, "무관 품목은 0이어야 함");
        // 복합어 "안락의자" -> 상위어 "의자" 매칭
        assert!(thesaurus_score(&normalize("안락의자"), &normalize("의자"), &[]) >= 0.75);
        // 다의어 오탐 방지: "기타비품"이 악기("피아노")로, "키보드"가 "칠판"으로 연결되면 안 됨
        assert_eq!(thesaurus_score(&normalize("기타비품"), &normalize("피아노"), &[]), 0.0);
        assert_eq!(thesaurus_score(&normalize("키보드"), &normalize("칠판"), &[]), 0.0);
    }

    #[test]
    fn embedding_bytes_roundtrip() {
        let v = vec![0.25f32, -0.5, 0.75, 1.0];
        let b = embedding_to_bytes(&v);
        let v2 = bytes_to_embedding(&b);
        assert_eq!(v, v2);
    }

    #[test]
    fn calibrate_e5_behavior() {
        assert_eq!(calibrate_e5_cosine(0.74), 0.0);
        assert!(calibrate_e5_cosine(0.84) >= 0.55);
        assert!(calibrate_e5_cosine(0.92) >= 0.75);
    }
}
