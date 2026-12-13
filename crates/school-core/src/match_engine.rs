//! 텍스트 정규화·초성 검색·편집거리(Levenshtein) 유사도 매칭.
//! plan.md §3.2 3단계(DB 유사도 매칭), §4.2 다중 조건 검색(초성 지원)에 대응.

use crate::model::{parse_date_ymd, Asset};
use chrono::NaiveDate;
use serde::Serialize;

/// 한글 완성형 음절에서 초성만 추출해 초성 문자열을 만든다.
/// 예: "예취기" -> "ㅇㅊㄱ", "회의실" -> "ㅎㅇㅅ"
pub fn choseong_of(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        let cp = ch as u32;
        if (0xAC00..=0xD7A3).contains(&cp) {
            let idx = (cp - 0xAC00) / 588; // 21*28
            const INITIALS: [char; 19] = [
                'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ',
                'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
            ];
            out.push(INITIALS[idx as usize]);
        } else {
            out.push(ch);
        }
    }
    out
}

/// 한글 완성형 음절에서 초성만 추출해 공백·구두점을 제거한 초성 문자열을 만든다.
/// 예: "예취기" -> "ㅇㅊㄱ", "냉장 냉동고" -> "ㄴㅈㄴㄷㄱ"
pub fn choseong_compact(text: &str) -> String {
    choseong_of(text)
        .chars()
        .filter(|c| c.is_alphanumeric() || ('\u{3131}'..='\u{314E}').contains(c))
        .collect()
}

fn is_choseong_query(q: &str) -> bool {
    let trimmed = q.trim();
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| ('\u{3131}'..='\u{314E}').contains(&c) || c == ' ')
}

/// 검색어 매칭: 부분문자열(공백·구두점 무시 정규화) 또는 초성 부분문자열.
pub fn matches_query(asset: &Asset, raw_query: &str) -> bool {
    let q = raw_query.trim();
    if q.is_empty() {
        return true;
    }
    let hay_norm = normalize(&format!(
        "{} {} {} {} {} {}",
        asset.asset_manage_no,
        asset.asset_class_no,
        asset.item_name,
        asset.spec,
        asset.location,
        asset.actual_location
    ));
    let q_norm = normalize(q);
    if !q_norm.is_empty() && hay_norm.contains(&q_norm) {
        return true;
    }
    if is_choseong_query(q) {
        // 초성 검색은 품명·보관장소 안에서만 매칭한다.
        // 규격(spec)에는 기관명("인천광역시교육청…주문제작") 같은 잡음이 섞여
        // ㅇㅊㄱ 같은 초성이 오탐을 만들기 때문이다. 필드 경계를 넘는 매칭도 막는다.
        let q_compact: String = q.chars().filter(|c| *c != ' ').collect();
        for field in [&asset.item_name, &asset.location, &asset.actual_location] {
            if choseong_compact(field).contains(&q_compact) {
                return true;
            }
        }
    }
    false
}

pub fn is_choseong_only(q: &str) -> bool {
    is_choseong_query(q.trim())
}

/// 문자 바이그램 집합 (정규화 후). 짧은 품명 검색의 연관 후보를 빠르게 좁히는
/// 문자 n-gram 인덱스용 — 신경망 임베딩 없이도 오타·부분일치에 강하다.
pub fn bigrams_of(normalized: &str) -> std::collections::HashSet<String> {
    let chars: Vec<char> = normalized.chars().collect();
    let mut out = std::collections::HashSet::new();
    if chars.len() < 2 {
        if let Some(c) = chars.first() {
            out.insert(c.to_string());
        }
        return out;
    }
    for w in chars.windows(2) {
        out.insert(w.iter().collect());
    }
    out
}

/// 두 바이그램 집합의 Dice 계수 (0.0~1.0).
pub fn dice_of_sets(
    a: &std::collections::HashSet<String>,
    b: &std::collections::HashSet<String>,
) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    2.0 * inter / (a.len() + b.len()) as f64
}

/// 정규화 문자열끼리 바이그램 Dice (직접 계산용 편의 함수).
pub fn bigram_dice(a_norm: &str, b_norm: &str) -> f64 {
    dice_of_sets(&bigrams_of(a_norm), &bigrams_of(b_norm))
}

/// 연관 품명 추천용 점수 (0.0~1.0): 정규화 쿼리 vs 품명 정규화형 기준.
/// 완전일치/접두/부분일치 > 초성 > 오타(Levenshtein)·바이그램 유사 순으로 가중한다.
/// `choseong_name`은 품명의 초성 문자열. 초성 쿼리가 아니면 초성 점수는 쓰지 않는다.
pub fn name_score(
    q_norm: &str,
    q_raw: &str,
    name_norm: &str,
    choseong_name: &str,
    spec_norms: &[String],
) -> f64 {
    if q_norm.is_empty() || name_norm.is_empty() {
        return 0.0;
    }
    if name_norm == q_norm {
        return 1.0;
    }
    let mut best = 0.0f64;
    if name_norm.starts_with(q_norm) {
        best = best.max(0.90 + 0.08 * (q_norm.chars().count() as f64 / name_norm.chars().count().max(1) as f64));
    } else if name_norm.contains(q_norm) {
        best = best.max(0.82);
    }
    // 초성 검색 (예: ㅇㅊㄱ → 예취기, ㄴㅈㄴㄷㄱ → 냉장 냉동고). 품명 초성 안에서만 본다 (오탐 방지).
    if is_choseong_query(q_raw.trim()) {
        let qc: String = q_raw.chars().filter(|c| *c != ' ').collect();
        if !qc.is_empty() && choseong_compact(choseong_name).contains(&qc) {
            best = best.max(0.86);
        }
    }
    // 규격(모델명 등)에 쿼리가 있으면 품명 연관 후보로 포함하되 가중을 낮춘다.
    for s in spec_norms {
        if !s.is_empty() && s.contains(q_norm) {
            best = best.max(0.72);
        }
    }
    // 오타·부분 유사: 바이그램 Dice 와 Levenshtein 유사도의 최대값.
    let dice = bigram_dice(q_norm, name_norm);
    best = best.max(dice * 0.78);
    for s in spec_norms {
        if !s.is_empty() {
            best = best.max(bigram_dice(q_norm, s) * 0.62);
        }
    }
    // Levenshtein 은 짧은 품명에서만 (긴 문자열에서는 바이그램으로 충분하고 빠르다).
    let (ql, nl) = (q_norm.chars().count(), name_norm.chars().count());
    if ql >= 2 && nl <= 20 && (ql as i64 - nl as i64).abs() <= 3 {
        best = best.max(similarity(q_norm, name_norm) * 0.82);
    }
    best
}

/// 검색 결과에 덧붙일 '연관 물품' 1건의 점수 (0.0~1.0).
/// 품명·규격·장소 유사도 기준이며, 초성/숫자만으로 된 쿼리는 연관 산출에 쓰지 않는다
/// (부분일치·초성 완전검색이 이미 정확히 잡으므로 오탐만 늘어날 수 있다).
pub fn relevance_score(asset: &Asset, raw_query: &str) -> f64 {
    let q = raw_query.trim();
    if q.is_empty() || is_choseong_query(q) {
        return 0.0;
    }
    if q.chars().all(|c| c.is_ascii_digit() || c == '-' || c == ' ') {
        return 0.0;
    }
    let q_norm = normalize(q);
    if q_norm.is_empty() {
        return 0.0;
    }
    let spec = normalize(&asset.spec);
    let specs: Vec<String> = if spec.is_empty() { Vec::new() } else { vec![spec] };
    name_score(
        &q_norm,
        q,
        &normalize(&asset.item_name),
        &choseong_of(&asset.item_name),
        &specs,
    )
}

/// 매칭 비교용 정규화: 소문자, 공백·하이픈·구두점·밑줄 제거.
pub fn normalize(text: &str) -> String {
    text.chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Levenshtein 편집 거리 (문자 단위).
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = std::cmp::min(
                std::cmp::min(prev[j] + 1, cur[j - 1] + 1),
                prev[j - 1] + cost,
            );
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// 0.0~1.0 정규화 유사도 (1.0 = 완전 일치).
pub fn similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (normalize(a), normalize(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let maxlen = a.chars().count().max(b.chars().count()) as f64;
    1.0 - (levenshtein(&a, &b) as f64 / maxlen)
}

/// OCR 광학 혼동 행렬(Visual Confusion Matrix) 기반 치환 비용(0.0~1.0).
/// 인쇄 라벨·자산 태그에서 시각적으로 자주 혼동되는 문자 쌍(예: 0↔O↔Q, 6↔8, 1↔I↔L, 5↔S, 4↔6)은
/// 일반 무관 문자 치환(1.0)보다 낮은 비용을 부여해 OCR 1~2자 오인을 정밀하게 복원한다.
pub fn ocr_char_sub_cost(a: char, b: char) -> f64 {
    if a == b {
        return 0.0;
    }
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    match (x, y) {
        // 매우 높은 광학 혼동 쌍 (고리/직선/대칭 형태 동일)
        ('0', 'o')
        | ('0', 'q')
        | ('o', 'q')
        | ('1', 'i')
        | ('1', 'l')
        | ('i', 'l')
        | ('6', '8')
        | ('5', 's')
        | ('2', 'z')
        | ('8', 'b')
        | ('9', 'g')
        | ('c', 'g')
        | ('u', 'v') => 0.35,
        // 중간 광학 혼동 쌍 (저해상도·반사광·표 선 간섭 시 빈발)
        ('0', '6')
        | ('0', '8')
        | ('0', '9')
        | ('0', 'd')
        | ('1', '7')
        | ('3', '8')
        | ('4', '6')
        | ('4', '9')
        | ('5', '6')
        | ('6', 'b')
        | ('7', 't')
        | ('8', '9')
        | ('b', 'd')
        | ('e', 'f')
        | ('h', 'n')
        | ('k', 'r')
        | ('m', 'n')
        | ('p', 'r') => 0.50,
        _ => 1.0,
    }
}

/// OCR 광학 혼동 가중 편집 거리 (Weighted Levenshtein Distance).
pub fn ocr_weighted_distance(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len() as f64;
    }
    if b.is_empty() {
        return a.len() as f64;
    }
    let mut prev: Vec<f64> = (0..=b.len()).map(|j| j as f64).collect();
    let mut cur: Vec<f64> = vec![0.0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i as f64;
        for j in 1..=b.len() {
            let sub = prev[j - 1] + ocr_char_sub_cost(a[i - 1], b[j - 1]);
            let del = prev[j] + 1.0;
            let ins = cur[j - 1] + 1.0;
            cur[j] = sub.min(del).min(ins);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// OCR 광학 혼동 가중 유사도 (0.0~1.0).
pub fn ocr_weighted_similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (normalize(a), normalize(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let maxlen = a.chars().count().max(b.chars().count()) as f64;
    (1.0 - (ocr_weighted_distance(&a, &b) / maxlen)).clamp(0.0, 1.0)
}

/// 텍스트에서 물품관리번호/목록번호로 보이는 토큰을 추출한다.
/// 하이픈 포함 숫자열, 또는 공백으로 나뉜 숫자·영문 혼합 토큰.
pub fn extract_id_tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '|' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>')) {
        let t = token.trim().trim_matches(|c| matches!(c, '.' | '/' | '\\'));
        if t.is_empty() {
            continue;
        }
        let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
        let has_separator_shape = t.contains('-') && digits >= 4;
        let plain_shape = digits >= 6 && t.chars().all(|c| c.is_ascii_alphanumeric());
        if has_separator_shape || plain_shape {
            if !out.iter().any(|x| x == t) {
                out.push(t.to_string());
            }
        }
    }
    out
}

/// 한국 학교·공공기관 RFID 물품 스티커에서 구조화 추출한 필드 정보.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ParsedSticker {
    /// 고정 폭 8자리-8자리 조달청 물품분류번호 (예: "44101501-23234323", 표 열 붙음 분리 포함)
    pub class_nos_8_8: Vec<String>,
    /// OCR 누락/오인 포함 6~9자리-6~9자리 분류번호 유사 후보 (예: "4101503-2400123")
    pub class_nos_fuzzy: Vec<String>,
    /// 조달청 8자리 물품식별번호(뒤 8자리) + 앞부분 일부 (스크래치·접힘으로 앞 8자리가 잘린 "001-23457416", "5001-23457416" 복구)
    pub item_id_suffixes_8: Vec<(String, String)>,
    /// 취득일자 후보 (YYYY-MM-DD 등 유효한 달력 날짜, 1985~2040)
    pub acq_dates: Vec<String>,
    /// 내용연수 (예: "(6년)" -> Some(6))
    pub life_years: Option<u32>,
    /// 취득단가/금액 후보 (5~9자리 숫자, 표 열 붙음 잔여 숫자 포함)
    pub prices: Vec<i64>,
    /// 모델명·규격 영숫자 토큰 (예: "C35920KG", "CLP-680DW", "L6270")
    pub model_tokens: Vec<String>,
    /// 3자리 교실번호(100~999) 및 장소/부서 핵심 단어
    pub room_numbers: Vec<String>,
    pub room_words: Vec<String>,
    /// 한국 물품 스티커 고유 키워드 히트 수 (분류번호, 취득일자, 취득단가, 규격명, KKR-, M0000 등)
    pub anchor_hits: usize,
}

const STICKER_ANCHOR_KEYWORDS: &[&str] = &[
    "분류번호",
    "물품관리번호",
    "물품목록번호",
    "관리번호",
    "목록번호",
    "취득일자",
    "취득단가",
    "취득일",
    "규격명",
    "품명",
    "비고",
    "내용연수",
    "운용부서",
    "보관장소",
    "자산번호",
    "조달청",
    "kkr",
    "rfid",
    "m0000",
    "0ae00",
];

fn is_8_8_sep(c: char) -> bool {
    matches!(c, '-' | '–' | '—' | '_' | '~' | '·')
}

/// OCR 텍스트에서 고정폭 `8자리-8자리` 조달청 물품분류번호를 추출한다.
/// 표 옆 열(취득단가 등)이 바로 붙어 `"44101501-232343233780.190"`처럼 읽히거나,
/// 왼쪽 표 세로선/잡음 1자리(`"943212105-22431443"`)가 앞에 붙은 경우에도
/// 고정폭 8자리-8자리 조달청 분류번호를 정확히 분리하고,
/// 뒤에 붙은 숫자 잔여분은 취득단가 후보(`glued_prices`)로 회수한다.
fn extract_8_8_class_nos(text: &str) -> (Vec<String>, Vec<i64>) {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out: Vec<String> = Vec::new();
    let mut glued_prices: Vec<i64> = Vec::new();
    let mut i = 0usize;
    while i + 17 <= n {
        // 정상 경계(앞이 비-숫자) 또는 표 세로선 1자리 오인 접두(앞에 숫자 딱 1개) 허용
        let left_clean = i == 0 || !chars[i - 1].is_ascii_digit();
        let left_single_border = i >= 1
            && chars[i - 1].is_ascii_digit()
            && (i == 1 || !chars[i - 2].is_ascii_digit())
            && chars[i] != '0';
        if (left_clean || left_single_border)
            && chars[i..i + 8].iter().all(|c| c.is_ascii_digit())
            && is_8_8_sep(chars[i + 8])
            && chars[i + 9..i + 17].iter().all(|c| c.is_ascii_digit())
        {
            // 전체 물품관리번호(`8-8-YYYYMMDD-N`)의 접두부인 경우는 분류번호 단독 추출에서 제외하여
            // DB에 없는 순번(`-10`)이 다른 순번(`-1`)으로 자동 매칭되는 사고를 원천 차단한다.
            if i + 17 < n && is_8_8_sep(chars[i + 17]) {
                let mut k = i + 18;
                let mut seg_digits = 0usize;
                while k < n && chars[k].is_ascii_digit() {
                    seg_digits += 1;
                    k += 1;
                }
                if seg_digits >= 4 {
                    while k < n && (chars[k].is_ascii_alphanumeric() || is_8_8_sep(chars[k])) {
                        k += 1;
                    }
                    i = k;
                    continue;
                }
            }
            let p1: String = chars[i..i + 8].iter().collect();
            let p2: String = chars[i + 9..i + 17].iter().collect();
            let cls = format!("{p1}-{p2}");
            if !out.contains(&cls) {
                out.push(cls);
            }
            // 뒤에 바로 붙은 숫자/쉼표/점 잔여분에서 가격 후보 회수 (예: "3780.190" -> 3780190)
            let mut j = i + 17;
            let mut tail = String::new();
            while j < n && (chars[j].is_ascii_digit() || matches!(chars[j], ',' | '.')) {
                tail.push(chars[j]);
                j += 1;
            }
            if !tail.is_empty() {
                let digits: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
                if (5..=9).contains(&digits.len()) {
                    if let Ok(v) = digits.parse::<i64>() {
                        if v >= 10_000 && !glued_prices.contains(&v) {
                            glued_prices.push(v);
                        }
                    }
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    (out, glued_prices)
}

/// `chars[pos..]` 가 전체 물품관리번호(`...-YYYYMMDD...`)의 세 번째 숫자 구간으로 이어지는지 판별한다.
/// DB에 없는 순번(`-99`)이 앞 8-8 분류번호만으로 다른 순번(`-1`)에 자동 매칭되는 사고를 차단한다.
fn has_trailing_manage_no_date_tail(chars: &[char], after_second_part: usize) -> Option<usize> {
    let n = chars.len();
    if after_second_part < n && is_8_8_sep(chars[after_second_part]) {
        let mut k = after_second_part + 1;
        let mut seg_digits = 0usize;
        while k < n && chars[k].is_ascii_digit() {
            seg_digits += 1;
            k += 1;
        }
        if seg_digits >= 4 {
            while k < n && (chars[k].is_ascii_alphanumeric() || is_8_8_sep(chars[k])) {
                k += 1;
            }
            return Some(k);
        }
    }
    None
}

/// OCR에서 1~2자리 누락된 `6~9자리-6~9자리` 분류번호 후보 추출 (예: "4101503-2400123").
fn extract_fuzzy_class_nos(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let s1 = i;
        while i < n && chars[i].is_ascii_digit() {
            i += 1;
        }
        let len1 = i - s1;
        if (6..=9).contains(&len1) && i < n && is_8_8_sep(chars[i]) {
            let sep_idx = i;
            i += 1;
            let s2 = i;
            while i < n && chars[i].is_ascii_digit() {
                i += 1;
            }
            let len2 = i - s2;
            if (6..=9).contains(&len2) {
                if let Some(skip_to) = has_trailing_manage_no_date_tail(&chars, i) {
                    i = skip_to;
                    continue;
                }
                let p1: String = chars[s1..sep_idx].iter().collect();
                let p2: String = chars[s2..i].iter().collect();
                let cand = format!("{p1}-{p2}");
                if !out.contains(&cand) {
                    out.push(cand);
                }
            }
        }
    }
    out
}

/// 조달청 8자리 물품식별번호(뒤 8자리) 추출: 앞 8자리가 긁힘·접힘·워터마크로 일부 잘려도
/// `(2~9자리 숫자)-(정확히 8자리 숫자)` 형태(예: `001-23457416`, `5001-23457416`, `58101530-20855752`)를 회수한다.
fn extract_item_id_suffixes_8(text: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut i = 0usize;
    while i < n {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let s1 = i;
        while i < n && chars[i].is_ascii_digit() {
            i += 1;
        }
        let len1 = i - s1;
        if (2..=9).contains(&len1) && i < n && is_8_8_sep(chars[i]) {
            let sep = i;
            let s2 = i + 1;
            if s2 + 8 <= n && chars[s2..s2 + 8].iter().all(|c| c.is_ascii_digit()) {
                if let Some(skip_to) = has_trailing_manage_no_date_tail(&chars, s2 + 8) {
                    i = skip_to;
                    continue;
                }
                let p1: String = chars[s1..sep].iter().collect();
                let p2: String = chars[s2..s2 + 8].iter().collect();
                let pair = (p1, p2);
                if !out.contains(&pair) {
                    out.push(pair);
                }
            }
        }
    }
    out
}

/// OCR 텍스트에서 유효한 취득일자(YYYY-MM-DD / YYYY.MM.DD / YYYY/MM/DD) 추출.
/// 표 세로선이 숫자로 오인되어 `"52020-01-30(6)"`처럼 연도 앞에 1자리 잡음이 붙은 경우도 복구한다.
fn extract_dates(text: &str) -> Vec<NaiveDate> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out: Vec<NaiveDate> = Vec::new();
    let mut i = 0usize;
    while i + 8 <= n {
        // 앞에 2자리 이상 숫자가 연속으로 붙은 긴 코드(예: 16자리 분류번호) 중간은 제외하고,
        // 0~1자리 잡음(표 선 오인 '5') 뒤의 1990~2035-MM-DD 는 날짜로 허용한다.
        let left_digits_2 =
            i >= 2 && chars[i - 1].is_ascii_digit() && chars[i - 2].is_ascii_digit();
        if !left_digits_2 && chars[i..i + 4].iter().all(|c| c.is_ascii_digit()) {
            let y_str: String = chars[i..i + 4].iter().collect();
            if let Ok(y) = y_str.parse::<i32>() {
                if (1990..=2038).contains(&y)
                    && i + 4 < n
                    && matches!(chars[i + 4], '-' | '.' | '/')
                {
                    let mut j = i + 5;
                    let mut m_str = String::new();
                    while j < n && chars[j].is_ascii_digit() && m_str.len() < 2 {
                        m_str.push(chars[j]);
                        j += 1;
                    }
                    if !m_str.is_empty() && j < n && matches!(chars[j], '-' | '.' | '/') {
                        j += 1;
                        let mut d_str = String::new();
                        while j < n && chars[j].is_ascii_digit() && d_str.len() < 2 {
                            d_str.push(chars[j]);
                            j += 1;
                        }
                        if j == n || !chars[j].is_ascii_digit() {
                            if let (Ok(m), Ok(d)) = (m_str.parse::<u32>(), d_str.parse::<u32>()) {
                                if let Some(dt) = NaiveDate::from_ymd_opt(y, m, d) {
                                    if !out.contains(&dt) {
                                        out.push(dt);
                                    }
                                    i = j;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// OCR 텍스트에서 쉼표/점 구분 금액(5~9자리) 추출.
fn extract_prices(text: &str) -> Vec<i64> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || matches!(c, '|' | '/' | '(' | ')' | '[' | ']')) {
        let trimmed = tok.trim_matches(|c: char| !c.is_ascii_digit());
        if trimmed.is_empty() || trimmed.contains('-') {
            continue;
        }
        if (trimmed.contains(',') || trimmed.contains('.'))
            && trimmed.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '.')
        {
            // 점 구분 날짜("2020.01.30")가 금액(20,200,130)으로 오인되는 것을 차단한다.
            let dot_parts: Vec<&str> = trimmed.split('.').collect();
            if dot_parts.len() == 3
                && dot_parts[0].len() == 4
                && (1..=2).contains(&dot_parts[1].len())
                && (1..=2).contains(&dot_parts[2].len())
                && dot_parts[0].parse::<i32>().is_ok_and(|y| (1990..=2038).contains(&y))
            {
                continue;
            }
            let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
            if (5..=9).contains(&digits.len()) {
                if let Ok(v) = digits.parse::<i64>() {
                    if v >= 10_000 && !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
    }
    out
}

/// 영문+숫자 혼합 모델 코드 토큰 추출 (예: "C35920KG", "CLP-680DW", "L6270").
fn extract_model_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | '|' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | '/' | '\\'
            )
    }) {
        let t = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if t.len() < 4 || t.len() > 24 {
            continue;
        }
        let upper = t.to_ascii_uppercase();
        if upper.starts_with("KKR") || upper.starts_with("M000") || upper.starts_with("RFID") {
            continue;
        }
        let has_alpha = t.chars().any(|c| c.is_ascii_alphabetic());
        let has_digit = t.chars().any(|c| c.is_ascii_digit());
        if has_alpha && has_digit && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            let norm = normalize(t);
            if norm.len() >= 4 && !out.contains(&norm) {
                out.push(norm);
            }
        }
    }
    out
}

/// 교실 호수(100~999) 및 한글 장소/부서 토큰 추출.
fn extract_room_info(text: &str) -> (Vec<String>, Vec<String>) {
    let mut nums = Vec::new();
    let mut words = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i + 3 <= n {
        let left_ok = i == 0 || !chars[i - 1].is_ascii_digit();
        let right_ok = i + 3 == n || !chars[i + 3].is_ascii_digit();
        if left_ok
            && right_ok
            && matches!(chars[i], '1'..='9')
            && chars[i + 1].is_ascii_digit()
            && chars[i + 2].is_ascii_digit()
        {
            // 호수 문맥 확인: RFID 스티커 하단 `/307전담교사실2`, `/303전공` 처럼 '/' 바로 뒤 호수를 허용하고,
            // 하이픈·소수점·쉼표(금액 뒤 3자리)·곱셈기호(규격 치수 800×400×800)·영문자 인접은 제외한다.
            let before_bad = i > 0
                && matches!(
                    chars[i - 1],
                    '-' | '.' | ',' | '×' | 'x' | 'X' | '*' | 'a'..='z' | 'A'..='Z'
                );
            let after_bad = i + 3 < n
                && matches!(
                    chars[i + 3],
                    'a'..='z' | 'A'..='Z' | '.' | ',' | '×' | '*'
                );
            // 바로 뒤에 한글이 붙은 경우(예: "415단7863" 같은 잡음 vs "/307전담교사실" 같은 실제 호수) 구분:
            // '/' 바로 뒤이거나, 뒤가 공백/끝/'호'이거나, 뒤에 장소 관련 문자가 이어질 때만 호수로 채택한다.
            let after_is_kor =
                i + 3 < n && ('\u{AC00}'..='\u{D7A3}').contains(&chars[i + 3]);
            let preceded_by_slash = i > 0 && chars[i - 1] == '/';
            let after_ok = if after_is_kor && !preceded_by_slash {
                let tail: String = chars[i + 3..(i + 9).min(n)].iter().collect();
                tail.starts_with('호')
                    || [
                        "교실", "교사", "실습", "전공", "음악", "미술", "과학", "보건", "행정",
                        "교장", "교무", "상담", "도서", "직업", "전담", "컴퓨", "특화", "준비",
                    ]
                    .iter()
                    .any(|k| tail.starts_with(k))
            } else {
                true
            };
            if !before_bad && !after_bad && after_ok {
                let num: String = chars[i..i + 3].iter().collect();
                if !nums.contains(&num) {
                    nums.push(num);
                }
            }
        } else if i > 0
            && chars[i - 1] == '/'
            && matches!(chars[i], '1'..='9')
            && chars[i + 1].is_ascii_digit()
            && chars[i + 2].is_ascii_digit()
            && i + 3 < n
            && chars[i + 3].is_ascii_digit()
            && (i + 4 == n || !chars[i + 4].is_ascii_digit())
        {
            // RFID 스티커 하단 `/303전...` 이 `/3031-...`처럼 '전'이 숫자 1로 오인된 경우 앞 3자리 호수 복구
            let num: String = chars[i..i + 3].iter().collect();
            if !nums.contains(&num) {
                nums.push(num);
            }
        }
        i += 1;
    }

    // 한글 2글자 이상 장소·부서 키워드
    let mut cur = String::new();
    let push_word = |w: &str, words: &mut Vec<String>| {
        let len = w.chars().count();
        if len >= 2
            && len <= 14
            && (w.ends_with("실")
                || w.ends_with("부")
                || w.ends_with("관")
                || w.ends_with("홀")
                || w.contains("교실")
                || w.contains("교사실")
                || w.contains("실습")
                || w.contains("전공")
                || w.contains("행정")
                || w.contains("교장")
                || w.contains("교무")
                || w.contains("상담")
                || w.contains("준비"))
        {
            let s = w.to_string();
            if !words.contains(&s) {
                words.push(s);
            }
        }
    };
    for ch in text.chars() {
        if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
            cur.push(ch);
        } else if !cur.is_empty() {
            push_word(&cur, &mut words);
            cur.clear();
        }
    }
    if !cur.is_empty() {
        push_word(&cur, &mut words);
    }
    (nums, words)
}

/// OCR 텍스트에서 한국 물품 스티커의 구조화 필드를 1회 파싱한다.
pub fn parse_sticker_text(text: &str) -> ParsedSticker {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ParsedSticker::default();
    }
    let (class_nos_8_8, glued_prices) = extract_8_8_class_nos(trimmed);
    let class_nos_fuzzy = extract_fuzzy_class_nos(trimmed);
    let item_id_suffixes_8 = extract_item_id_suffixes_8(trimmed);
    let dates = extract_dates(trimmed);
    let mut prices = extract_prices(trimmed);
    for gp in glued_prices {
        if !prices.contains(&gp) {
            prices.push(gp);
        }
    }
    let model_tokens = extract_model_tokens(trimmed);
    let (room_numbers, room_words) = extract_room_info(trimmed);

    // "(6년)" 또는 날짜 바로 뒤의 "(6)" 패턴에서만 내용연수 추출 (일반 수량 "(2)" 오탐 방지)
    let mut life_years = None;
    let chars: Vec<char> = trimmed.chars().collect();
    for i in 0..chars.len() {
        if chars[i] == '(' && i + 2 < chars.len() && chars[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut ds = String::new();
            while j < chars.len() && chars[j].is_ascii_digit() && ds.len() < 2 {
                ds.push(chars[j]);
                j += 1;
            }
            let has_year_suffix = j < chars.len() && chars[j] == '년';
            let preceded_by_date_digit = j < chars.len()
                && chars[j] == ')'
                && i >= 8
                && chars[i - 1].is_ascii_digit()
                && chars[i - 2].is_ascii_digit()
                && (chars[i - 3] == '-' || chars[i - 3] == '.');
            if has_year_suffix || preceded_by_date_digit {
                if let Ok(y) = ds.parse::<u32>() {
                    if (1..=30).contains(&y) {
                        life_years = Some(y);
                        break;
                    }
                }
            }
        }
    }

    let low = normalize(trimmed);
    let anchor_hits = STICKER_ANCHOR_KEYWORDS
        .iter()
        .filter(|&&kw| low.contains(kw))
        .count();

    ParsedSticker {
        class_nos_8_8,
        class_nos_fuzzy,
        item_id_suffixes_8,
        acq_dates: dates.into_iter().map(|d| d.format("%Y-%m-%d").to_string()).collect(),
        life_years,
        prices,
        model_tokens,
        room_numbers,
        room_words,
        anchor_hits,
    }
}

/// 원본 텍스트 안에 target(정규화 기준)이 숫자/영문 경계를 지켜 독립 토큰으로 존재하는지 확인한다.
/// 예: "21101701-22407315-20170630-10" 에서 "...-1" 이 부분일치로 오탐되는 것을 막는다.
fn contains_id_with_boundary(raw_text: &str, target_norm: &str) -> bool {
    if target_norm.is_empty() {
        return false;
    }
    // 원문에서 영숫자+하이픈 연속 구간(토큰)을 추출해 정규화 비교
    let mut cur = String::new();
    let check = |tok: &str| -> bool {
        let tn = normalize(tok);
        !tn.is_empty() && tn == target_norm
    };
    for ch in raw_text.chars() {
        if ch.is_ascii_alphanumeric() || is_8_8_sep(ch) {
            cur.push(ch);
        } else if !cur.is_empty() {
            if check(&cur) {
                return true;
            }
            cur.clear();
        }
    }
    if !cur.is_empty() && check(&cur) {
        return true;
    }
    // 하이픈 없이 공백으로 쪼개진 경우(예: "21101701 22407315")는 행 단위 경계 확인 (모든 출현 위치 검사)
    for line in raw_text.lines() {
        let ln = normalize(line);
        if ln == target_norm {
            return true;
        }
        let line_low = line.to_ascii_lowercase();
        for (pos, _) in line_low.match_indices(target_norm) {
            let before_ok = line_low[..pos]
                .chars()
                .next_back()
                .map(|c| !c.is_ascii_alphanumeric() && !is_8_8_sep(c))
                .unwrap_or(true);
            let after_ok = line_low[pos + target_norm.len()..]
                .chars()
                .next()
                .map(|c| !c.is_ascii_alphanumeric() && !is_8_8_sep(c))
                .unwrap_or(true);
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// 두 금액이 정확히 같거나 OCR 광학 오인(예: 3760190 vs 3780190, 663564 vs 683564) 이내인지 확인한다.
fn price_match_level(sticker_prices: &[i64], asset: &Asset) -> u8 {
    let targets: Vec<i64> = [asset.acq_price, asset.unit_price]
        .into_iter()
        .filter(|&v| v >= 10_000)
        .collect();
    if targets.is_empty() || sticker_prices.is_empty() {
        return 0;
    }
    let mut best = 0u8;
    for &sp in sticker_prices {
        let s1 = sp.to_string();
        for &tp in &targets {
            if sp == tp {
                return 2;
            }
            let s2 = tp.to_string();
            if s1.len() == s2.len()
                && (levenshtein(&s1, &s2) <= 1 || ocr_weighted_distance(&s1, &s2) <= 1.05)
            {
                best = best.max(1);
            } else if s1.len() == s2.len() + 1 && s1.ends_with(&s2) && s2.len() >= 5 {
                // 표 세로선이 숫자 '1'로 앞에 붙은 경우(예: 1290404 vs 290404)
                best = best.max(1);
            }
        }
    }
    best
}

/// 모델 토큰이 대장 규격 문자열 안에 직접 포함되거나,
/// OCR 광학 혼동(0↔O↔Q, 6↔8, 1↔I↔L 등) 이내의 영숫자 토큰으로 일치하는지 판정한다.
fn model_token_matches_spec(mt: &str, raw_spec: &str, spec_norm: &str) -> bool {
    if spec_norm.is_empty() || mt.len() < 4 {
        return false;
    }
    if spec_norm.contains(mt)
        || (mt.len() >= 5 && spec_norm.contains(&mt[..mt.len() - 1]))
        || (mt.len() >= 5 && spec_norm.contains(&mt[1..]))
    {
        return true;
    }
    // 규격 문자열에서 영숫자 모델 토큰들을 뽑아 OCR 혼동 가중 유사도 비교
    // (예: "QBDX214" vs "OBDX214", "S0A9" vs "SOA9", "C3592OKG" vs "C35920KG",
    //  또는 치수가 뒤에 붙은 "0BDX2141400" 안의 "OBDX214" 슬라이딩 매칭)
    for spec_tok in extract_model_tokens(raw_spec) {
        if spec_tok.len() >= 4
            && (spec_tok.len() as isize - mt.len() as isize).abs() <= 1
            && ocr_weighted_similarity(mt, &spec_tok) >= 0.84
        {
            return true;
        }
        if spec_tok.len() >= 5 && mt.len() > spec_tok.len() && mt.is_ascii() {
            let win = spec_tok.len();
            for start in 0..=(mt.len() - win) {
                if ocr_weighted_similarity(&mt[start..start + win], &spec_tok) >= 0.86 {
                    return true;
                }
            }
        }
    }
    false
}

fn asset_room_number(asset: &Asset) -> Option<String> {
    if !asset.actual_location.trim().is_empty() {
        let (nums, _) = extract_room_info(&asset.actual_location);
        if let Some(first) = nums.into_iter().next() {
            return Some(first);
        }
    }
    let (nums, _) = extract_room_info(&asset.location);
    nums.into_iter().next()
}

/// 이미 파싱된 `ParsedSticker`를 재사용해 후보 1건의 다중 신호 유사도 점수(0.0~1.0)를 계산한다.
pub fn score_asset_parsed(asset: &Asset, recognized_text: &str, parsed: &ParsedSticker) -> f64 {
    let text = recognized_text.trim();
    if text.is_empty() {
        return 0.0;
    }
    let manage_norm = normalize(&asset.asset_manage_no);
    let class_norm = normalize(&asset.asset_class_no);
    let tokens = extract_id_tokens(text);
    let token_norms: Vec<String> = tokens.iter().map(|t| normalize(t)).collect();

    // 1) 물품관리번호 정확 일치 (엄격 경계) -> 1.00
    if !manage_norm.is_empty()
        && (token_norms.iter().any(|tn| tn == &manage_norm)
            || contains_id_with_boundary(text, &manage_norm))
    {
        return 1.0;
    }

    // 2) 물품분류번호(목록번호) 일치:
    //    - 16자리 조달청 8-8 형식은 표 열 붙음 분리(parsed.class_nos_8_8)도 허용
    //    - 짧은 구 분류번호(예: "1042")는 양측 경계 일치만 허용
    let is_16digit_class = class_norm.len() == 16 && class_norm.chars().all(|c| c.is_ascii_digit());
    let clean_class_hit = !class_norm.is_empty()
        && (token_norms.iter().any(|tn| tn == &class_norm)
            || contains_id_with_boundary(text, &class_norm));
    let fixed_8_8_hit = is_16digit_class
        && parsed
            .class_nos_8_8
            .iter()
            .any(|c| normalize(c) == class_norm);

    if clean_class_hit || fixed_8_8_hit {
        // 보조 신호가 전혀 없는 짧은 단독 분류번호 쿼리("1042")는 기존 호환 점수 0.97 반환
        let has_corroborators = !parsed.acq_dates.is_empty()
            || !parsed.prices.is_empty()
            || !parsed.model_tokens.is_empty()
            || !parsed.room_numbers.is_empty()
            || !parsed.room_words.is_empty();
        if clean_class_hit && !is_16digit_class && !has_corroborators {
            return 0.97;
        }
        let mut score: f64 = if clean_class_hit { 0.91 } else { 0.90 };

        // 취득일자 교차 검증 (+0.06 일치 / -0.09 불일치)
        if !parsed.acq_dates.is_empty() {
            if let Some(asset_dt) = parse_date_ymd(&asset.acq_date) {
                let asset_ymd = asset_dt.format("%Y-%m-%d").to_string();
                if parsed.acq_dates.iter().any(|d| d == &asset_ymd) {
                    score += 0.06;
                } else {
                    score -= 0.09;
                }
            }
        }

        // 보관장소(교실 호수·장소명·운용부서) 교차 검증 (+0.04 일치 / -0.03 다른 호수)
        let loc_all = format!(
            "{} {} {}",
            asset.location, asset.actual_location, asset.dept_name
        );
        let loc_norm = normalize(&loc_all);
        let mut room_matched = false;
        let mut room_word_matched = false;
        if let Some(asset_rnum) = asset_room_number(asset) {
            if !parsed.room_numbers.is_empty() {
                if parsed.room_numbers.iter().any(|r| r == &asset_rnum) {
                    score += 0.045;
                    room_matched = true;
                } else {
                    score -= 0.035;
                }
            }
        } else if !parsed.room_numbers.is_empty() || !parsed.room_words.is_empty() {
            // 스티커에 교실/장소가 찍혀 있는데 대장 장소가 비어 있으면 호수 일치 물품과 구분한다.
            score -= 0.025;
        }
        if !parsed.room_words.is_empty() && !loc_norm.is_empty() {
            if parsed
                .room_words
                .iter()
                .any(|w| loc_norm.contains(&normalize(w)))
            {
                score += if room_matched { 0.015 } else { 0.025 };
                room_word_matched = true;
            }
        }
        let _ = room_word_matched;

        // 취득단가/금액 교차 검증
        match price_match_level(&parsed.prices, asset) {
            2 => score += 0.015,
            1 => score += 0.01,
            _ => {}
        }

        // 규격/모델명 토큰 교차 검증 (OCR 광학 혼동 0↔O↔Q, 6↔8 등 보정 포함)
        let spec_norm = normalize(&asset.spec);
        if !spec_norm.is_empty()
            && parsed
                .model_tokens
                .iter()
                .any(|mt| model_token_matches_spec(mt, &asset.spec, &spec_norm))
        {
            score += 0.015;
        }

        return score.clamp(0.70, 0.995);
    }

    // 3) 폴백: 퍼지 ID 유사도(최대 0.90 캡으로 -1 vs -10 자동매칭 원천 차단) + 모델/품명/규격 유사도
    let mut best = 0.0f64;
    for tok in &tokens {
        best = best.max(similarity(tok, &asset.asset_manage_no).min(0.90));
        best = best.max((similarity(tok, &asset.asset_class_no) * 0.96).min(0.88));
    }
    // 16자리 8-8 분류번호 1~2자리 OCR 누락/오인 복구 (예: 4101503-2400123 vs 44101503-24406123)
    // 반드시 취득일자·호수·모델명 등 2개 이상 보조 신호와 교차 검증될 때만 0.95+로 상승한다.
    let spec_norm = normalize(&asset.spec);
    let model_matches_spec =
        |mt: &str| -> bool { model_token_matches_spec(mt, &asset.spec, &spec_norm) };
    if is_16digit_class {
        let loc_all = format!(
            "{} {} {}",
            asset.location, asset.actual_location, asset.dept_name
        );
        let loc_norm = normalize(&loc_all);
        let asset_left8 = &class_norm[..8];
        let asset_right8 = &class_norm[8..16];

        // 3-a) 조달청 8자리 물품식별번호(뒤 8자리) 정확 일치 또는 1자리 광학 혼동 일치(6↔8 등) + 앞부분 꼬리/유사도 복구
        //      (스크래치·접힘·파란 RFID 워터마크로 앞 8자리 일부가 훼손된 스티커 구제)
        for (p_left, p_right) in &parsed.item_id_suffixes_8 {
            let right_exact = p_right == asset_right8;
            let right_ocr_1 = !right_exact
                && p_right.len() == 8
                && levenshtein(p_right, asset_right8) == 1
                && ocr_weighted_distance(p_right, asset_right8) <= 0.50;
            if !right_exact && !right_ocr_1 {
                continue;
            }
            let left_tail_ok = asset_left8.ends_with(p_left.as_str())
                || (p_left.len() >= 3 && asset_left8.ends_with(&p_left[p_left.len() - 3..]))
                || (p_left.len() >= 4
                    && ocr_weighted_similarity(
                        &p_left[p_left.len() - 4..],
                        &asset_left8[asset_left8.len() - 4..],
                    ) >= 0.85)
                || (p_left.len() >= 6 && ocr_weighted_similarity(p_left, asset_left8) >= 0.80);
            let mut boosted: f64 = match (right_exact, left_tail_ok) {
                (true, true) => 0.89,
                (true, false) => 0.85,
                (false, true) => 0.87,
                (false, false) => 0.82,
            };
            let mut corroborators = usize::from(left_tail_ok && right_exact);
            let mut date_mismatch = false;
            let mut room_matched = false;
            let mut room_mismatch = false;

            if !parsed.acq_dates.is_empty() {
                if let Some(asset_dt) = parse_date_ymd(&asset.acq_date) {
                    let asset_ymd = asset_dt.format("%Y-%m-%d").to_string();
                    if parsed.acq_dates.iter().any(|d| d == &asset_ymd) {
                        boosted += 0.055;
                        corroborators += 1;
                    } else {
                        boosted -= 0.10;
                        date_mismatch = true;
                    }
                }
            }
            if let Some(asset_rnum) = asset_room_number(asset) {
                if !parsed.room_numbers.is_empty() {
                    if parsed.room_numbers.iter().any(|r| r == &asset_rnum) {
                        boosted += 0.05;
                        corroborators += 1;
                        room_matched = true;
                    } else {
                        boosted -= 0.045;
                        room_mismatch = true;
                    }
                }
            } else if !parsed.room_numbers.is_empty() || !parsed.room_words.is_empty() {
                boosted -= 0.025;
            }
            if !parsed.room_words.is_empty() && !loc_norm.is_empty() {
                if parsed
                    .room_words
                    .iter()
                    .any(|w| loc_norm.contains(&normalize(w)))
                {
                    boosted += if room_matched { 0.02 } else { 0.025 };
                    corroborators += 1;
                }
            }
            match price_match_level(&parsed.prices, asset) {
                2 => {
                    boosted += 0.025;
                    corroborators += 1;
                }
                1 => {
                    boosted += 0.015;
                    corroborators += 1;
                }
                _ => {}
            }
            if parsed.model_tokens.iter().any(|mt| model_matches_spec(mt)) {
                boosted += 0.02;
                corroborators += 1;
            }
            let name_norm_c = normalize(&asset.item_name);
            if name_norm_c.chars().count() >= 2 && normalize(text).contains(&name_norm_c) {
                boosted += 0.015;
                corroborators += 1;
            }
            // 호수 일치 물품은 0.995까지 허용하고, 호수가 비어 있거나 미일치 물품은 0.955로 상한을 두어
            // 동일 기종 중 실제 호수가 일치하는 물품과 빈 장소 행이 0.03 미만으로 겹치지 않도록 분리한다.
            let cap = if date_mismatch || room_mismatch {
                0.91
            } else if room_matched && corroborators >= 2 {
                0.995
            } else if corroborators >= 2 {
                0.955
            } else {
                0.92
            };
            best = best.max(boosted.min(cap));
        }

        // 3-b) 16자리 8-8 전체 퍼지 유사도(광학 혼동 가중 포함) + 다중 보조 신호 합의
        for cf in parsed.class_nos_8_8.iter().chain(parsed.class_nos_fuzzy.iter()) {
            let s88_raw = similarity(cf, &asset.asset_class_no);
            let s88_ocr = ocr_weighted_similarity(cf, &asset.asset_class_no);
            if s88_raw >= 0.78 || s88_ocr >= 0.84 {
                let s88 = s88_raw.max(s88_ocr * 0.98);
                let mut boosted = (s88 * 0.92).min(0.87);
                let mut corroborators = 0usize;
                let mut date_mismatch = false;
                let mut room_matched = false;
                let mut room_mismatch = false;
                if !parsed.acq_dates.is_empty() {
                    if let Some(asset_dt) = parse_date_ymd(&asset.acq_date) {
                        let asset_ymd = asset_dt.format("%Y-%m-%d").to_string();
                        if parsed.acq_dates.iter().any(|d| d == &asset_ymd) {
                            boosted += 0.06;
                            corroborators += 1;
                        } else {
                            boosted -= 0.08;
                            date_mismatch = true;
                        }
                    }
                }
                if let Some(asset_rnum) = asset_room_number(asset) {
                    if !parsed.room_numbers.is_empty() {
                        if parsed.room_numbers.iter().any(|r| r == &asset_rnum) {
                            boosted += 0.045;
                            corroborators += 1;
                            room_matched = true;
                        } else {
                            boosted -= 0.04;
                            room_mismatch = true;
                        }
                    }
                } else if !parsed.room_numbers.is_empty() || !parsed.room_words.is_empty() {
                    boosted -= 0.025;
                }
                if parsed.model_tokens.iter().any(|mt| model_matches_spec(mt)) {
                    boosted += 0.025;
                    corroborators += 1;
                }
                match price_match_level(&parsed.prices, asset) {
                    2 => {
                        boosted += 0.035;
                        corroborators += 1;
                    }
                    1 => {
                        boosted += 0.015;
                        corroborators += 1;
                    }
                    _ => {}
                }
                // 분류번호 근접(>=0.80) + 3개 이상 독립 필드(취득일·호수·모델·금액) 일치하고 모순 없음
                if corroborators >= 3 && !date_mismatch && !room_mismatch {
                    boosted += 0.065;
                }
                let cap = if date_mismatch || room_mismatch {
                    0.91
                } else if room_matched && corroborators >= 2 {
                    0.992
                } else if corroborators >= 2 {
                    0.960
                } else {
                    0.92
                };
                best = best.max(boosted.min(cap));
            }
        }
    }

    // 모델명 토큰이 규격에 정확히 포함되면 높은 검수 후보 점수 부여 (스티커 미판독 기기 외형 사진도 모델명으로 추천)
    if !spec_norm.is_empty() {
        let model_hits = parsed
            .model_tokens
            .iter()
            .filter(|mt| model_matches_spec(mt))
            .count();
        if model_hits > 0 {
            let mut mscore = (0.72 + (model_hits.min(2) as f64) * 0.05).min(0.84);
            if let Some(asset_dt) = parse_date_ymd(&asset.acq_date) {
                if parsed
                    .acq_dates
                    .iter()
                    .any(|d| d == &asset_dt.format("%Y-%m-%d").to_string())
                {
                    mscore += 0.05;
                }
            }
            best = best.max(mscore);
        }
    }

    // 품명/규격 텍스트 유사도: 전체 원문 + 각 OCR 줄 단위로도 비교.
    // 단, 스티커에 취득일자·물품식별번호가 명확히 존재하는데 해당 물품과 모순되면 단순 품명 일치 점수를 감점한다.
    let mut text_penalty = 0.0f64;
    if !parsed.acq_dates.is_empty() {
        if let Some(asset_dt) = parse_date_ymd(&asset.acq_date) {
            let asset_ymd = asset_dt.format("%Y-%m-%d").to_string();
            if !parsed.acq_dates.iter().any(|d| d == &asset_ymd) {
                text_penalty += 0.14;
            }
        }
    }
    if is_16digit_class && !parsed.item_id_suffixes_8.is_empty() {
        let asset_right8 = &class_norm[8..16];
        if !parsed
            .item_id_suffixes_8
            .iter()
            .any(|(_, r)| r == asset_right8)
        {
            text_penalty += 0.10;
        }
    }
    let name_norm = normalize(&asset.item_name);
    let text_norm = normalize(text);
    let mut txt_score = similarity(text, &asset.item_name).min(0.90);
    txt_score = txt_score.max((similarity(text, &asset.spec) * 0.92).min(0.88));
    if name_norm.chars().count() >= 2 && text_norm.contains(&name_norm) {
        txt_score = txt_score.max(0.76);
    }
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        txt_score = txt_score.max((similarity(l, &asset.item_name) * 0.80).min(0.76));
        txt_score = txt_score.max((similarity(l, &asset.spec) * 0.84).min(0.82));
    }
    best = best.max((txt_score - text_penalty).max(0.0));
    best
}

/// 후보 1건과의 유사도 점수 (0.0~1.0).
pub fn score_asset(asset: &Asset, recognized_text: &str) -> f64 {
    let parsed = parse_sticker_text(recognized_text);
    score_asset_parsed(asset, recognized_text, &parsed)
}

/// 자동 매칭 유일성·마진 게이트:
/// - 경로 1: 관리번호 1.0 완전일치 (단독)
/// - 경로 2: 복합 신호 점수 >= 0.95 이면서 2위 후보와 격차 >= 0.03 (동점/모호 시 검수 큐로 안전 회송)
pub fn select_auto_match<'a>(
    candidates: &[(&'a Asset, f64)],
    threshold: f64,
) -> Option<(&'a Asset, f64)> {
    let (top_asset, top_score) = *candidates.first()?;
    let second_score = candidates.get(1).map(|(_, s)| *s).unwrap_or(0.0);
    // 경로 1: 물품관리번호 완전 일치 (유일)
    if top_score >= 0.999 && second_score < 0.999 {
        return Some((top_asset, top_score));
    }
    // 경로 2: 분류번호 + 취득일자/장소/규격 복합 일치 (임계치 및 2위와의 격차 >= 0.03 충족)
    let eff_thresh = threshold.clamp(0.70, 0.995);
    if top_score >= eff_thresh && (candidates.len() == 1 || top_score - second_score >= 0.03) {
        return Some((top_asset, top_score));
    }
    None
}

/// 전체 물품에서 상위 후보를 찾는다 (점수 내림차순).
pub fn find_candidates<'a>(assets: &'a [Asset], text: &str, limit: usize) -> Vec<(&'a Asset, f64)> {
    find_candidates_with_context(assets, text, limit, None)
}

/// 현재 작업 장소(active_location) 문맥을 반영해 상위 후보를 찾는다.
/// 동일 점수일 때 현재 교실 물품 > 미확인 물품 순으로 우선 배치한다.
pub fn find_candidates_with_context<'a>(
    assets: &'a [Asset],
    text: &str,
    limit: usize,
    active_location: Option<&str>,
) -> Vec<(&'a Asset, f64)> {
    let parsed = parse_sticker_text(text);
    let active_loc = active_location.map(str::trim).filter(|s| !s.is_empty());
    let mut scored: Vec<(&Asset, f64)> = assets
        .iter()
        .map(|a| {
            let mut s = score_asset_parsed(a, text, &parsed);
            // 사용자가 '현재 작업 교실'을 명시한 경우 문맥 가점을 주되,
            // 교실 설정을 바꾸지 않고 이동한 실수로 95% 자동매칭선을 단독 돌파하지 않도록 상한을 제한한다.
            if let Some(loc) = active_loc {
                if s >= 0.90 && (a.location == loc || a.actual_location == loc) {
                    let cap = if s >= 0.94 { 0.992 } else { 0.945 };
                    s = (s + 0.03).min(cap);
                }
            }
            (a, s)
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();
    scored.sort_by(|(ax, sx), (ay, sy)| {
        sy.partial_cmp(sx)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let loc_match = |a: &Asset| -> u8 {
                    match active_loc {
                        Some(loc) if a.location == loc || a.actual_location == loc => 0,
                        _ => 1,
                    }
                };
                loc_match(ax).cmp(&loc_match(ay))
            })
            .then_with(|| {
                let unchk = |a: &Asset| -> u8 {
                    if a.status == crate::model::STATUS_UNCHECKED {
                        0
                    } else {
                        1
                    }
                };
                unchk(ax).cmp(&unchk(ay))
            })
            .then_with(|| ax.asset_manage_no.cmp(&ay.asset_manage_no))
    });
    scored.truncate(limit);
    scored
}

/// 자동 확정 기본 임계값: 복합 신호 95% 이상 + 유일성 마진(2위와 3%p 이상) 충족 시 자동 귀속한다.
pub const AUTO_MATCH_THRESHOLD: f64 = 0.95;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Asset {
        Asset {
            asset_manage_no: "1042-20240115-3".into(),
            asset_class_no: "1042".into(),
            item_name: "예취기".into(),
            spec: "예취기 HS-500".into(),
            location: "312 전공2-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn choseong() {
        assert_eq!(choseong_of("예취기"), "ㅇㅊㄱ");
        assert_eq!(choseong_of("회의실 A"), "ㅎㅇㅅ A");
        assert!(matches_query(&sample(), "ㅇㅊㄱ"));
        assert!(matches_query(&sample(), "예취"));
        assert!(matches_query(&sample(), "1042-20240115"));
        assert!(!matches_query(&sample(), "전동드릴"));
        // 구두점/하이픈만 있는 쿼리는 전체 매칭되면 안 된다
        assert!(!matches_query(&sample(), "---"));
        assert!(!matches_query(&sample(), "..."));
        // 규격 속 기관명 초성은 매칭하지 않는다 (인천교육청 오탐 방지)
        let mut polluted = sample();
        polluted.item_name = "보관용선반".into();
        polluted.spec = "인천광역시교육청미추홀학교주문제작".into();
        assert!(!matches_query(&polluted, "ㅇㅊㄱ"));
    }

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("abc", "abc"), 0);
        assert_eq!(levenshtein("abc", "abd"), 1);
        assert_eq!(levenshtein("", "ab"), 2);
        assert!((similarity("예취기", "예취기") - 1.0).abs() < 1e-9);
        assert!(similarity("예취기", "예취미") > 0.6);
    }

    #[test]
    fn scoring() {
        let a = sample();
        assert_eq!(score_asset(&a, "관리번호 1042-20240115-3"), 1.0);
        assert_eq!(score_asset(&a, "1042"), 0.97);
        let s = score_asset(&a, "1042-20240115-8");
        assert!(s > 0.8 && s < AUTO_MATCH_THRESHOLD, "={s}");
        let assets = vec![sample(), Asset { asset_manage_no: "2000-1-1".into(), asset_class_no: "2000".into(), ..Default::default() }];
        let cands = find_candidates(&assets, "1042-20240115-3", 5);
        assert_eq!(cands[0].0.asset_manage_no, "1042-20240115-3");
        assert_eq!(cands[0].1, 1.0);
    }

    #[test]
    fn related_name_scoring() {
        // 오타 쿼리에서도 연관 점수가 임계(0.6)를 넘는다
        let a = sample();
        assert!(relevance_score(&a, "예취미") >= 0.5, "{}", relevance_score(&a, "예취미"));
        assert!(relevance_score(&a, "예취") >= 0.9);
        assert_eq!(relevance_score(&a, "예취기"), 1.0);
        // 무관한 쿼리는 낮다
        assert!(relevance_score(&a, "전동드릴") < 0.4, "{}", relevance_score(&a, "전동드릴"));
        // 규격 모델명 쿼리도 품명 후보로 잡힌다 (HS-500)
        assert!(relevance_score(&a, "HS-500") >= 0.6, "{}", relevance_score(&a, "HS-500"));
        // 초성·숫자 쿼리는 연관 산출 제외
        assert_eq!(relevance_score(&a, "ㅇㅊㄱ"), 0.0);
        assert_eq!(relevance_score(&a, "1042"), 0.0);
        // 바이그램 Dice 기본 동작
        assert!((bigram_dice("예취기", "예취기") - 1.0).abs() < 1e-9);
        assert!(bigram_dice("예취기", "전동드릴") < 0.2);
    }

    #[test]
    fn token_extraction() {
        let toks = extract_id_tokens("번호: 1042-20240115-3 품명 예취기 수량 2");
        assert!(toks.iter().any(|t| t == "1042-20240115-3"), "{toks:?}");
    }

    #[test]
    fn no_id_prefix_collision_and_spaced_choseong() {
        let a1 = Asset {
            asset_manage_no: "21101701-22407315-20170630-1".into(),
            asset_class_no: "21101701-22407315".into(),
            item_name: "냉장 냉동고".into(),
            location: "101호".into(),
            ..Default::default()
        };
        let a10 = Asset {
            asset_manage_no: "21101701-22407315-20170630-10".into(),
            asset_class_no: "21101701-22407315".into(),
            item_name: "냉장 냉동고".into(),
            location: "202호".into(),
            ..Default::default()
        };
        // -10 스캔 시 -1이 1.0으로 충돌하면 안 된다
        assert!(score_asset(&a1, "21101701-22407315-20170630-10") < AUTO_MATCH_THRESHOLD);
        assert_eq!(score_asset(&a10, "21101701-22407315-20170630-10"), 1.0);
        let pair = [a1.clone(), a10.clone()];
        let cands = find_candidates(&pair, "21101701-22407315-20170630-10", 5);
        assert_eq!(cands[0].0.asset_manage_no, "21101701-22407315-20170630-10");
        // 같은 목록번호(0.97) 동점 시 현재 작업 장소(202호) 우선
        let ctx_cands = find_candidates_with_context(&pair, "21101701-22407315", 5, Some("202호"));
        assert_eq!(ctx_cands[0].0.location, "202호");
        // 공백이 있는 품명도 공백 없는 초성 쿼리로 검색되어야 한다
        assert!(matches_query(&a1, "ㄴㅈㄴㄷㄱ"));
    }

    #[test]
    fn structured_rfid_sticker_disambiguation_and_margin_guard() {
        let canon_307 = Asset {
            asset_manage_no: "44101501-23234323-20200130-1".into(),
            asset_class_no: "44101501-23234323".into(),
            item_name: "복사기".into(),
            spec: "Canon imageRUNNER ADVANCE C3592OKG".into(),
            acq_date: "2020-01-30".into(),
            acq_price: 3_760_190,
            location: "307 전담교사실2".into(),
            ..Default::default()
        };
        let canon_311 = Asset {
            asset_manage_no: "44101501-23234323-20200227-1".into(),
            asset_class_no: "44101501-23234323".into(),
            item_name: "복사기".into(),
            spec: "Canon imageRUNNER ADVANCE C3592OKG".into(),
            acq_date: "2020-02-27".into(),
            acq_price: 3_760_190,
            location: "311 진로상담실".into(),
            ..Default::default()
        };
        // 표 열 붙음(44101501-232343233780.190), 표 선 오인 날짜(52020-01-30), 슬래시 호수(/307)
        let ocr = "44101501-232343233780.190\n52020-01-30(6)\nKR-CAE/307전담교사실2";
        let assets = vec![canon_307.clone(), canon_311.clone()];
        let cands = find_candidates(&assets, ocr, 5);
        let picked = select_auto_match(&cands, AUTO_MATCH_THRESHOLD).expect("307호 자동매칭");
        assert_eq!(picked.0.asset_manage_no, canon_307.asset_manage_no);

        // 퍼지 7-7 분류번호 + 4개 독립 보조신호(날짜·호수·모델·금액)로 동일 기종 2대 중 303호 구분
        let epson_303 = Asset {
            asset_manage_no: "44101503-24406123-20220303-1".into(),
            asset_class_no: "44101503-24406123".into(),
            item_name: "다기능복사기".into(),
            spec: "Epson L6270A".into(),
            acq_date: "2022-03-03".into(),
            acq_price: 290_404,
            location: "303 전공2-3(외식직무실습실1)".into(),
            ..Default::default()
        };
        let epson_304 = Asset {
            asset_manage_no: "44101503-24406123-20220303-2".into(),
            location: "304 전공2-4".into(),
            ..epson_303.clone()
        };
        let epson_ocr = "4101503-2400123\n1290.404\n2022-03-03(6년)\nPH/L6270A\n/3031-182";
        let ep_pair = vec![epson_303.clone(), epson_304.clone()];
        let ep_cands = find_candidates(&ep_pair, epson_ocr, 5);
        let ep_picked = select_auto_match(&ep_cands, AUTO_MATCH_THRESHOLD).expect("303호 자동매칭");
        assert_eq!(ep_picked.0.asset_manage_no, epson_303.asset_manage_no);

        // 호수 신호 없이 완전 동점인 동일 기종 2대는 margin 가드가 자동매칭을 차단해야 한다
        let tied_ocr = "44101503-24406123\n2022-03-03\nL6270A";
        let tied_cands = find_candidates(&ep_pair, tied_ocr, 5);
        assert!(select_auto_match(&tied_cands, AUTO_MATCH_THRESHOLD).is_none());

        // 쉼표 금액 뒤 3자리(3,760,190 / 290,404)는 교실 호수로 오추출되면 안 된다
        let p_price = parse_sticker_text("취득단가 3,760,190\n금액 290,404\n/307전담교사실2");
        assert_eq!(p_price.room_numbers, vec!["307".to_string()]);

        // DB에 없는 순번(-99) 전체 관리번호 스캔 시 같은 분류번호의 다른 순번(-1)으로 자동 매칭되면 안 된다
        let missing_serial = "44101501-23234323-20200130-99";
        let only_one = vec![canon_307.clone()];
        let ms_cands = find_candidates(&only_one, missing_serial, 5);
        assert!(select_auto_match(&ms_cands, AUTO_MATCH_THRESHOLD).is_none());
    }

    #[test]
    fn ocr_confusion_weighted_similarity_and_border_prefix_recovery() {
        // 광학 혼동 쌍(6↔8, 0↔O↔Q, 4↔6)은 무관 문자 치환보다 훨씬 높은 유사도를 반환해야 한다
        let sim_68 = ocr_weighted_similarity("58101530-20855752", "56101530-20855752");
        let sim_unrelated = ocr_weighted_similarity("5X101530-20855752", "56101530-20855752");
        assert!(sim_68 > sim_unrelated + 0.03, "sim_68={sim_68}, sim_unrelated={sim_unrelated}");
        assert!(ocr_weighted_similarity("QBDX214", "OBDX214") >= 0.90);
        assert!(ocr_weighted_similarity("C3592OKG", "C35920KG") >= 0.90);
        assert!(ocr_weighted_similarity("S0A9", "SOA9") >= 0.90);

        // 표 세로선이 숫자 1자리로 앞에 붙은 9자리-8자리("943212105-22431443")에서 8-8 분류번호 복구
        let parsed = parse_sticker_text("분류번호\n943212105-22431443\n2017-01-31(6년)");
        assert!(
            parsed.class_nos_8_8.contains(&"43212105-22431443".to_string()),
            "9자리 앞 표선 1자리 제거 후 8-8 추출 기대: {:?}",
            parsed.class_nos_8_8
        );

        // 모델명 광학 혼동 매칭(QBDX214 ↔ OBDX214, S0A9 ↔ SOA-9)
        let spec_raw = "실험대, 대신, 01m OBDX214 1400×900×740mm";
        let spec_norm = normalize(spec_raw);
        assert!(model_token_matches_spec("qbdx214", spec_raw, &spec_norm));
        assert!(!model_token_matches_spec("zzzz999", spec_raw, &spec_norm));
    }
}
