//! 도메인 모델. DB 컬럼명·값은 plan.md §2.1 스키마를 따르되,
//! 구 단일 HTML 앱이 쓰던 보조 컬럼(qty/unit_price/orig_status/life_years)과
//! 사진 구분 명칭(전체외형 등)도 호환 유지한다.

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

pub const STATUS_UNCHECKED: &str = "미확인";
pub const STATUS_IN_USE: &str = "운용중";
pub const STATUS_DISPOSAL: &str = "불용대상";
pub const STATUS_MOVED: &str = "위치변경";
pub const STATUSES: [&str; 4] = [STATUS_UNCHECKED, STATUS_IN_USE, STATUS_DISPOSAL, STATUS_MOVED];

/// 유효한 실사 상태 값인지 확인한다.
pub fn is_valid_status(status: &str) -> bool {
    STATUSES.contains(&status.trim())
}

/// plan.md 사진 역할: 스티커근접 / 물품전체 / 파손증빙
pub const ROLE_STICKER: &str = "스티커근접";
pub const ROLE_WHOLE: &str = "물품전체";
pub const ROLE_DAMAGE: &str = "파손증빙";
pub const ROLES: [&str; 3] = [ROLE_STICKER, ROLE_WHOLE, ROLE_DAMAGE];

/// 구 명칭(전체외형·분류스티커·파손부위)을 신규 역할명으로 변환.
pub fn normalize_role(role: &str) -> String {
    match role.trim() {
        "전체외형" | "물품전체" | "whole" => ROLE_WHOLE.to_string(),
        "분류스티커" | "스티커근접" | "스티커" | "sticker" => ROLE_STICKER.to_string(),
        "파손부위" | "파손증빙" | "damage" => ROLE_DAMAGE.to_string(),
        other => other.to_string(),
    }
}

/// 허용된 사진 역할(구 명칭 포함)인지 확인한다.
pub fn is_valid_role(role: &str) -> bool {
    ROLES.contains(&normalize_role(role).as_str())
}

/// HWPX 대표사진 우선순위: 물품전체 > 스티커근접 > 파손증빙
pub fn rep_role_priority(role: &str) -> usize {
    match normalize_role(role).as_str() {
        ROLE_WHOLE => 0,
        ROLE_STICKER => 1,
        ROLE_DAMAGE => 2,
        _ => 3,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    pub asset_manage_no: String,
    pub asset_class_no: String,
    pub item_name: String,
    pub spec: String,
    pub acq_date: String,
    pub acq_price: i64,
    pub qty: i64,
    pub unit_price: i64,
    pub dept_name: String,
    pub location: String,
    pub actual_location: String,
    pub status: String,
    pub remark: String,
    /// 구 앱 호환 보조 컬럼
    pub orig_status: String,
    pub life_years: String,
    pub updated_at: String,
    /// 실번호 (예: "109", "111-1", "200~201") — DB 정렬·필터 기준
    #[serde(default)]
    pub room_no: String,
    /// 실명 (예: "보건실", "판매실습실(전공)")
    #[serde(default)]
    pub room_name: String,
    /// 실제 확인 장소 실번호
    #[serde(default)]
    pub actual_room_no: String,
    /// 실제 확인 장소 실명
    #[serde(default)]
    pub actual_room_name: String,
    /// 마지막으로 실사 상태·장소·사유 또는 사진을 반영한 교사명 (빈 문자열이면 미지정/데스크톱)
    #[serde(default)]
    pub updated_by: String,
    /// 교사가 실사/사진 작업을 수행한 최근 시각 (엑셀 재동기화 updated_at과 분리)
    #[serde(default)]
    pub inspected_at: String,
}

impl Default for Asset {
    fn default() -> Self {
        Asset {
            asset_manage_no: String::new(),
            asset_class_no: String::new(),
            item_name: String::new(),
            spec: String::new(),
            acq_date: String::new(),
            acq_price: 0,
            qty: 1,
            unit_price: 0,
            dept_name: String::new(),
            location: String::new(),
            actual_location: String::new(),
            status: STATUS_UNCHECKED.to_string(),
            remark: String::new(),
            orig_status: String::new(),
            life_years: String::new(),
            updated_at: String::new(),
            room_no: String::new(),
            room_name: String::new(),
            actual_room_no: String::new(),
            actual_room_name: String::new(),
            updated_by: String::new(),
            inspected_at: String::new(),
        }
    }
}

/// 원본 보관장소 문자열을 `(실번호, 실명)`으로 분리한다.
/// 예:
/// - `"109 보건실"` -> `("109", "보건실")`
/// - `"109 (보건실)"` -> `("109", "보건실")` (멱등 파싱)
/// - `"111-1 판매실습실(전공)"` -> `("111-1", "판매실습실(전공)")`
/// - `"200~201 조립실습실1,2(중고)"` -> `("200~201", "조립실습실1,2(중고)")`
/// - `"410-1"` -> `("410-1", "")`
/// - `"복도"` / `"2층 쉼터"` -> `("", "복도")` / `("", "2층 쉼터")`
pub fn parse_room_parts(raw: &str) -> (String, String) {
    let s = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        return (String::new(), String::new());
    }
    // 선두 실번호 패턴: 숫자(1~4자리) + 선택(-숫자 | ~숫자)
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i > 4 {
        return (String::new(), s);
    }
    // "2층 쉼터", "3층 ...", "1학년" 등 한글 단위가 바로 붙은 층/학년 표기는 실번호로 보지 않음
    let mut end = i;
    if end < bytes.len() && (bytes[end] == b'-' || bytes[end] == b'~') {
        let sep_pos = end;
        end += 1;
        let sub_start = end;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == sub_start {
            end = sep_pos;
        }
    }
    // 실번호 뒤에 공백·괄호·문자열 끝만 허용 (예: "109", "109 보건실", "109 (보건실)", "109(보건실)")
    let rest = &s[end..];
    if rest.is_empty() {
        return (s[..end].to_string(), String::new());
    }
    let next_ch = rest.chars().next().unwrap_or('\0');
    if next_ch != ' ' && next_ch != '(' {
        return (String::new(), s);
    }
    let room_no = s[..end].to_string();
    let mut room_name = rest.trim().to_string();
    // 바깥 괄호 한 쌍만 균형 검사 후 제거 (예: "(보건실)" -> "보건실", "(판매실습실(전공))" -> "판매실습실(전공)")
    if let Some(inner) = room_name.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        let mut depth = 0i32;
        let mut balanced = true;
        for ch in inner.chars() {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth < 0 {
                    balanced = false;
                    break;
                }
            }
        }
        if balanced && depth == 0 {
            room_name = inner.trim().to_string();
        }
    }
    (room_no, room_name)
}

/// `(실번호, 실명)`을 `"실번호 (실명)"` 형식으로 표기한다 (예: `"109 (보건실)"`).
pub fn format_room_display(room_no: &str, room_name: &str) -> String {
    let no = room_no.trim();
    let name = room_name.trim();
    match (no.is_empty(), name.is_empty()) {
        (true, true) => String::new(),
        (false, true) => no.to_string(),
        (true, false) => name.to_string(),
        (false, false) => format!("{no} ({name})"),
    }
}

/// 임의의 보관장소 문자열을 `"실번호 (실명)"` 표준 표기 문자열로 변환한다.
pub fn format_location_str(raw: &str) -> String {
    let (no, name) = parse_room_parts(raw);
    format_room_display(&no, &name)
}

/// 실번호 기준 자연 정렬 키 (실번호 있는 실 우선 → 숫자 오름차순 → 부번호 오름차순 → 실명).
pub fn room_sort_key(room_no: &str, room_name: &str) -> (u8, u32, u8, u32, String, String) {
    let no = room_no.trim();
    if no.is_empty() {
        return (1, u32::MAX, 1, u32::MAX, String::new(), room_name.trim().to_string());
    }
    let mut main_end = 0usize;
    let bytes = no.as_bytes();
    while main_end < bytes.len() && bytes[main_end].is_ascii_digit() {
        main_end += 1;
    }
    let main_num = no[..main_end].parse::<u32>().unwrap_or(u32::MAX);
    let tail = &no[main_end..];
    let (sub_kind, sub_num) = if tail.is_empty() {
        (0u8, 0u32)
    } else {
        let sep = tail.as_bytes()[0];
        let digits: String = tail[1..].chars().take_while(|c| c.is_ascii_digit()).collect();
        let kind = if sep == b'-' { 1 } else { 2 };
        (kind, digits.parse::<u32>().unwrap_or(0))
    };
    (0, main_num, sub_kind, sub_num, no.to_string(), room_name.trim().to_string())
}

/// normalized room directory entry (`rooms` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomInfo {
    pub room_no: String,
    pub room_name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Photo {
    pub photo_id: i64,
    pub asset_manage_no: String,
    pub photo_role: String,
    pub mime_type: String,
    pub file_size: i64,
    pub width: i64,
    pub height: i64,
    pub ocr_raw_text: String,
    pub match_method: String,
    pub match_score: Option<f64>,
    pub captured_at: String,
    #[serde(default)]
    pub uploaded_by: String,
    #[serde(skip_serializing)]
    pub image_blob: Vec<u8>,
    #[serde(skip_serializing)]
    pub thumb_blob: Vec<u8>,
}

/// 사진 메타만 (BLOB 미포함, 목록·API 공지용)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhotoMeta {
    pub photo_id: i64,
    pub asset_manage_no: String,
    pub photo_role: String,
    pub mime_type: String,
    pub file_size: i64,
    pub width: i64,
    pub height: i64,
    pub ocr_raw_text: String,
    pub match_method: String,
    pub match_score: Option<f64>,
    pub captured_at: String,
    #[serde(default)]
    pub uploaded_by: String,
}

impl From<&Photo> for PhotoMeta {
    fn from(p: &Photo) -> Self {
        PhotoMeta {
            photo_id: p.photo_id,
            asset_manage_no: p.asset_manage_no.clone(),
            photo_role: p.photo_role.clone(),
            mime_type: p.mime_type.clone(),
            file_size: p.file_size,
            width: p.width,
            height: p.height,
            ocr_raw_text: p.ocr_raw_text.clone(),
            match_method: p.match_method.clone(),
            match_score: p.match_score,
            captured_at: p.captured_at.clone(),
            uploaded_by: p.uploaded_by.clone(),
        }
    }
}

/// 보유기간(내용연수) 기준 불용 가능 여부 자동 판정 결과.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisposalEligibility {
    /// 내용연수 경과 (오늘 >= 취득일 + 내용연수) → 불용 가능
    Eligible,
    /// 내용연수 미경과 (오늘 < 취득일 + 내용연수) → 불용 불가 (보유기간 잔여)
    NotYet,
    /// 취득일 또는 내용연수 미지정 → 판정 불가 (직접 확인 필요)
    Unknown,
}

impl DisposalEligibility {
    pub fn label(&self) -> &'static str {
        match self {
            DisposalEligibility::Eligible => "불용가능",
            DisposalEligibility::NotYet => "불용불가",
            DisposalEligibility::Unknown => "연수미지정",
        }
    }
}

/// 오늘 날짜와 취득일·내용연수를 비교한 상세 불용 판정 정보.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisposalCheck {
    pub status: DisposalEligibility,
    /// 핵심 라벨 ("불용가능" / "불용불가" / "연수미지정")
    pub label: String,
    /// 목록/배지용 짧은 요약 (예: "불용가능(9년 경과)" / "불용불가(잔여 3년 11개월)" / "연수미지정")
    pub short_text: String,
    /// 상세 화면/배너용 안내 문구
    pub detail_text: String,
    /// 내용연수(년)
    pub life_years: Option<u32>,
    /// 만료 예정일 ("YYYY-MM-DD", 계산 불가 시 빈 문자열)
    pub expiry_date: String,
    /// 만료일 기준 경과 일수 (>= 0: 경과, < 0: 만료까지 남은 일수 음수)
    pub days_diff: i64,
}

/// 다양한 날짜 표기("2017.06.30", "2024-01-15T00:00:00", "20170630")를 NaiveDate로 파싱.
pub fn parse_date_ymd(raw: &str) -> Option<NaiveDate> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .collect();
    if parts.len() >= 3 && parts[0].len() == 4 {
        let y: i32 = parts[0].parse().ok()?;
        let m: u32 = parts[1].parse().ok()?;
        let d: u32 = parts[2].parse().ok()?;
        if let Some(dt) = NaiveDate::from_ymd_opt(y, m, d) {
            return Some(dt);
        }
    }
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 8 {
        let y: i32 = digits[0..4].parse().ok()?;
        let m: u32 = digits[4..6].parse().ok()?;
        let d: u32 = digits[6..8].parse().ok()?;
        return NaiveDate::from_ymd_opt(y, m, d);
    }
    None
}

/// 내용연수 문자열("9", "10년", "5.0")에서 양의 정수 연수 추출.
pub fn parse_life_years(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // 첫 번째 숫자 토큰 추출 ("5년" -> "5", "7.0" -> "7")
    let num_part: String = s
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if num_part.is_empty() {
        return None;
    }
    let yrs = num_part.parse::<f64>().ok()?.round() as i64;
    if yrs > 0 && yrs <= 200 {
        Some(yrs as u32)
    } else {
        None
    }
}

fn add_years_clamped(base: NaiveDate, years: u32) -> Option<NaiveDate> {
    let ty = base.year().checked_add(years as i32)?;
    let m = base.month();
    let d = base.day();
    NaiveDate::from_ymd_opt(ty, m, d).or_else(|| {
        // 윤년 2월 29일 -> 평년 2월 28일
        if m == 2 && d == 29 {
            NaiveDate::from_ymd_opt(ty, 2, 28)
        } else {
            None
        }
    })
}

fn fmt_ym_span(total_days: i64) -> String {
    let days = total_days.abs();
    let years = days / 365;
    let months = (days % 365) / 30;
    let rem_days = (days % 365) % 30;
    if years > 0 && months > 0 {
        format!("{years}년 {months}개월")
    } else if years > 0 {
        format!("{years}년")
    } else if months > 0 {
        format!("{months}개월")
    } else {
        format!("{rem_days}일")
    }
}

/// 취득일 + 내용연수와 기준일(오늘)을 비교해 불용 가능 여부를 판정한다.
pub fn check_disposal_eligibility(
    acq_date_raw: &str,
    life_years_raw: &str,
    today: NaiveDate,
) -> DisposalCheck {
    let life = parse_life_years(life_years_raw);
    let acq = parse_date_ymd(acq_date_raw);
    match (acq, life) {
        (Some(acq_dt), Some(yrs)) => {
            let Some(expiry) = add_years_clamped(acq_dt, yrs) else {
                return DisposalCheck {
                    status: DisposalEligibility::Unknown,
                    label: "연수미지정".into(),
                    short_text: "연수미지정".into(),
                    detail_text: "내용연수 만료일 계산 불가".into(),
                    life_years: Some(yrs),
                    expiry_date: String::new(),
                    days_diff: 0,
                };
            };
            let diff = (today - expiry).num_days();
            let expiry_str = expiry.format("%Y-%m-%d").to_string();
            let expiry_dot = expiry.format("%Y.%m.%d.").to_string();
            let acq_dot = acq_dt.format("%Y.%m.%d.").to_string();
            if diff >= 0 {
                let over = fmt_ym_span(diff);
                let short_text = if diff == 0 {
                    format!("불용가능({yrs}년 만료)")
                } else {
                    format!("불용가능({yrs}년+{over} 경과)")
                };
                let detail_text = format!(
                    "불용가능 — 내용연수 {yrs}년 경과 (취득 {acq_dot} → 만료 {expiry_dot}, {over} 경과)"
                );
                DisposalCheck {
                    status: DisposalEligibility::Eligible,
                    label: "불용가능".into(),
                    short_text,
                    detail_text,
                    life_years: Some(yrs),
                    expiry_date: expiry_str,
                    days_diff: diff,
                }
            } else {
                let rem = fmt_ym_span(-diff);
                let short_text = format!("불용불가(잔여 {rem})");
                let detail_text = format!(
                    "불용불가(내용연수 미경과) — 만료예정 {expiry_dot}까지 {rem} 남음 (취득 {acq_dot} · 내용연수 {yrs}년)"
                );
                DisposalCheck {
                    status: DisposalEligibility::NotYet,
                    label: "불용불가".into(),
                    short_text,
                    detail_text,
                    life_years: Some(yrs),
                    expiry_date: expiry_str,
                    days_diff: diff,
                }
            }
        }
        (None, Some(yrs)) => DisposalCheck {
            status: DisposalEligibility::Unknown,
            label: "연수미지정".into(),
            short_text: format!("취득일미확인({yrs}년)"),
            detail_text: format!("불용판정 보류 — 내용연수 {yrs}년이나 취득일이 비어 있음"),
            life_years: Some(yrs),
            expiry_date: String::new(),
            days_diff: 0,
        },
        _ => DisposalCheck {
            status: DisposalEligibility::Unknown,
            label: "연수미지정".into(),
            short_text: "연수미지정".into(),
            detail_text: "보유기간(내용연수) 미지정 — 규격·상태 확인 후 판단 필요".into(),
            life_years: None,
            expiry_date: String::new(),
            days_diff: 0,
        },
    }
}

impl Asset {
    /// 오늘 날짜 기준 보유기간(내용연수) 불용 가능 여부 판정.
    pub fn disposal_check(&self) -> DisposalCheck {
        let today = chrono::Local::now().date_naive();
        check_disposal_eligibility(&self.acq_date, &self.life_years, today)
    }

    /// 지정 날짜 기준 보유기간(내용연수) 불용 가능 여부 판정 (테스트·기준일 지정용).
    pub fn disposal_check_on(&self, today: NaiveDate) -> DisposalCheck {
        check_disposal_eligibility(&self.acq_date, &self.life_years, today)
    }

    /// 등록 보관장소의 표준 표기 (`실번호 (실명)`, 예: `109 (보건실)`).
    pub fn display_location(&self) -> String {
        if !self.room_no.trim().is_empty() || !self.room_name.trim().is_empty() {
            format_room_display(&self.room_no, &self.room_name)
        } else {
            format_location_str(&self.location)
        }
    }

    /// 실제 확인 장소의 표준 표기 (`실번호 (실명)`).
    pub fn display_actual_location(&self) -> String {
        if !self.actual_room_no.trim().is_empty() || !self.actual_room_name.trim().is_empty() {
            format_room_display(&self.actual_room_no, &self.actual_room_name)
        } else {
            format_location_str(&self.actual_location)
        }
    }

    /// 유효 보관장소 표준 표기 (실제 확인 장소 우선, 없으면 등록 장소).
    pub fn effective_display_location(&self) -> String {
        let act = self.display_actual_location();
        if !act.is_empty() {
            act
        } else {
            self.display_location()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchFilter {
    pub query: String,
    pub status: String,
    pub location: String,
    /// 보유기간 불용 판정 필터: ""(전체) | "eligible"(불용가능) | "not_yet"(불용불가) | "unknown"(연수미지정)
    #[serde(default)]
    pub eligibility: String,
    /// 작업 교사 필터: ""(전체) | "__unworked__"(아직 아무도 작업 안 함) | "<교사명>"
    #[serde(default)]
    pub worker: String,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResult {
    pub total: usize,
    pub rows: Vec<Asset>,
    /// 조회 행의 사진 장수 (asset_manage_no -> count)
    pub photo_counts: std::collections::HashMap<String, i64>,
    /// 조회 행(정확+연관)의 보유기간(내용연수) 기준 불용 가능 여부 판정 (asset_manage_no -> DisposalCheck)
    #[serde(default)]
    pub disposal_checks: std::collections::HashMap<String, DisposalCheck>,
    /// 조회 행(정확+연관)에 작업을 수행한 교사명 목록 (asset_manage_no -> distinct teacher names)
    #[serde(default)]
    pub asset_workers: std::collections::HashMap<String, Vec<String>>,
    /// 의미 유사(예: 책상 -> 탁자) 연관 물품 목록 (정확 결과와 중복 제외)
    #[serde(default)]
    pub related_rows: Vec<RelatedAsset>,
    /// 사용 중인 의미 검색 엔진 설명 (예: "ONNX 의미임베딩" / "내장 유의어 사전")
    #[serde(default)]
    pub semantic_mode: String,
}

/// 의미 유사 검색으로 함께 추천된 물품 1건.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelatedAsset {
    pub asset: Asset,
    pub score: f64,
    /// 매칭 사유 ("의미유사(AI)" / "의미유사" / "유사표기")
    pub reason: String,
}

/// 품명 검색 시 자동으로 함께 떠오르는 연관 품명 추천 1건.
/// `count`는 DB에서 같은 품명을 가진 물품 수, `score`는 0.0~1.0 유사도.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NameSuggestion {
    pub item_name: String,
    /// 대표 물품의 물품분류(목록) 번호
    pub asset_class_no: String,
    /// 대표 물품의 규격 (검색 매칭 힌트용)
    pub spec: String,
    /// 같은 품명의 물품 수
    pub count: usize,
    /// 대표 물품 관리번호 (선택 시 바로 상세로 이동 가능)
    pub example_manage_no: String,
    /// 대표 보관장소들 (최대 3개)
    pub locations: Vec<String>,
    /// 쿼리와의 유사도 (0.0~1.0)
    pub score: f64,
    /// 추천 근거 ("일치" / "의미유사(AI)" / "의미유사" / "유사표기")
    #[serde(default)]
    pub reason: String,
}

/// 교사별 실사 작업 현황 집계 1건.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeacherStat {
    pub teacher: String,
    pub assets_worked: usize,
    pub photos_uploaded: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DbStats {
    pub total: usize,
    pub by_status: std::collections::HashMap<String, usize>,
    pub photos: usize,
    pub photo_assets: usize,
    /// 오늘 날짜 기준 내용연수 경과(불용가능) 물품 수
    #[serde(default)]
    pub eligible_disposal: usize,
    /// 오늘 날짜 기준 내용연수 미경과(불용불가) 물품 수
    #[serde(default)]
    pub not_yet_disposal: usize,
    /// 내용연수/취득일 미지정 물품 수
    #[serde(default)]
    pub unknown_disposal: usize,
    /// 교사별 작업 물품 수·업로드 사진 수
    #[serde(default)]
    pub by_teacher: Vec<TeacherStat>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub source_file: String,
    pub inserted: usize,
    pub updated: usize,
    pub excluded: usize,
    pub total_rows: usize,
    /// 엑셀 푸터에서 자동 탐지한 기관명 (없으면 빈 문자열)
    pub org: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn role_normalization() {
        assert_eq!(normalize_role("전체외형"), ROLE_WHOLE);
        assert_eq!(normalize_role("분류스티커"), ROLE_STICKER);
        assert_eq!(normalize_role("파손부위"), ROLE_DAMAGE);
        assert_eq!(normalize_role(ROLE_WHOLE), ROLE_WHOLE);
        assert!(rep_role_priority(ROLE_WHOLE) < rep_role_priority(ROLE_STICKER));
    }

    #[test]
    fn disposal_eligibility_by_life_years() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
        // 2017.06.30 취득 + 9년 = 2026.06.30 만료 -> 오늘(2026.12.12) 기준 불용가능
        let c1 = check_disposal_eligibility("2017.06.30", "9", today);
        assert_eq!(c1.status, DisposalEligibility::Eligible);
        assert_eq!(c1.expiry_date, "2026-06-30");
        assert!(c1.days_diff > 0);
        // 2021.11.24 취득 + 9년 = 2030.11.24 만료 -> 오늘 기준 불용불가
        let c2 = check_disposal_eligibility("2021.11.24", "9", today);
        assert_eq!(c2.status, DisposalEligibility::NotYet);
        assert_eq!(c2.expiry_date, "2030-11-24");
        assert!(c2.days_diff < 0);
        // 내용연수 공란 -> 연수미지정
        let c3 = check_disposal_eligibility("2010.03.29", "", today);
        assert_eq!(c3.status, DisposalEligibility::Unknown);
        // 윤년 취득일(2020-02-29) + 5년 -> 2025-02-28 만료 -> 불용가능
        let c4 = check_disposal_eligibility("2020-02-29", "5년", today);
        assert_eq!(c4.status, DisposalEligibility::Eligible);
        assert_eq!(c4.expiry_date, "2025-02-28");
    }

    #[test]
    fn room_parse_format_and_sort() {
        assert_eq!(parse_room_parts("109 보건실"), ("109".into(), "보건실".into()));
        assert_eq!(parse_room_parts("109 (보건실)"), ("109".into(), "보건실".into()));
        assert_eq!(
            parse_room_parts("111-1 판매실습실(전공)"),
            ("111-1".into(), "판매실습실(전공)".into())
        );
        assert_eq!(
            parse_room_parts("200~201 조립실습실1,2(중고)"),
            ("200~201".into(), "조립실습실1,2(중고)".into())
        );
        assert_eq!(parse_room_parts("410-1"), ("410-1".into(), "".into()));
        assert_eq!(parse_room_parts("2층 쉼터"), ("".into(), "2층 쉼터".into()));
        assert_eq!(parse_room_parts("복도"), ("".into(), "복도".into()));

        assert_eq!(format_location_str("109 보건실"), "109 (보건실)");
        assert_eq!(format_location_str("109 (보건실)"), "109 (보건실)");
        assert_eq!(format_location_str("111-1 판매실습실(전공)"), "111-1 (판매실습실(전공))");
        assert_eq!(format_location_str("410-1"), "410-1");
        assert_eq!(format_location_str("복도"), "복도");

        assert!(room_sort_key("99", "가") < room_sort_key("109", "보건실"));
        assert!(room_sort_key("111", "중3-2") < room_sort_key("111-1", "판매실습실(전공)"));
        assert!(room_sort_key("502", "된장제작실") < room_sort_key("", "복도"));
    }
}
