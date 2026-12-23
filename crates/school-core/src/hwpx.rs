//! HWPX 불용결정조서 생성.
//!
//! 양식: `assets/불용결정조서(직업부).hwpx.hwpx` (15열, 장부가액 2단 헤더).
//! kordoc으로 템플릿을 파싱해 확인한 구조(열 너비·테두리·글자 스타일·페이지)를
//! 그대로 보존한다: 헤더 XML과 표 헤더 2행, 제목·금액단위 문단, secPr, 표 틀은
//! 템플릿에서 verbatim으로 가져오고 데이터 행만 새로 조립한다.
//! 사진 열은 양식에 없으므로 사진 BLOB은 읽지 않는다(빠르고 파일이 가볍다).
//! 100건 단위 파일 분할은 유지한다.

use crate::db::Db;
use crate::error::{CoreError, CoreResult};
use crate::model::{parse_room_parts, Asset, STATUS_DISPOSAL};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static UID_SEQ: AtomicU64 = AtomicU64::new(3_000_000_000);
fn uid() -> u64 {
    UID_SEQ.fetch_add(1, Ordering::SeqCst) + 1
}

/// HWPX 출력 메타 정보 (학교명·제목·부서·사용용도·금액단위 등 자유 편집 가능).
/// - `org`: 학교명/기관명 (양식 내 기존 학교명/미추홀학교 문구 치환 + 보관기관명 열 반영)
/// - `title`: 문서 제목 직접 지정 (비면 `불용결정조서({dept})` 또는 양식 기본값)
/// - `date`: 불용결정일자 (비면 생성일)
/// - `dept`: 제목 괄호 부서명 (title이 비어 있을 때 적용, 비면 양식 기본값 유지)
/// - `usage`: 기본 사용용도 (10열 `사용용도` 입력, 비면 공란)
/// - `account`: 회계구분 (비면 공란), `opinion`: 처분의견 (비면 불용대상="폐기")
/// - `unit`: 단위 (비면 "개")
/// - `amount_unit`: 금액단위 문구 (비면 양식 기본 "(금액단위 : 원)" 유지)
/// - `replace_from`: 양식 내 치환할 기존 학교명/기관명 원문 (비면 미추홀학교/플레이스홀더 자동 치환)
/// - `name`: 작성자(호환 유지용)
#[derive(Debug, Clone, Default)]
pub struct HwpxMeta {
    pub org: String,
    pub title: String,
    pub date: String,
    pub dept: String,
    pub name: String,
    pub usage: String,
    pub account: String,
    pub opinion: String,
    pub unit: String,
    pub amount_unit: String,
    pub replace_from: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HwpxMode {
    All,
    Disposal,
    Done,
    Unchecked,
    Location(String),
}

pub struct HwpxRow {
    pub asset: Asset,
}

pub const HWPX_CHUNK: usize = 100;

/// 불용결정조서 15열 헤더 (장부가액은 단가/금액 2열로 갈라지는 구조).
pub const DISPOSAL_HEADERS: [&str; 15] = [
    "정부물품 분류번호",
    "품명",
    "규격",
    "단위",
    "수량",
    "장부가액",
    "장부가액",
    "취득일자",
    "물품상태",
    "사용용도",
    "불용사유",
    "불용결정일자",
    "회계구분",
    "보관기관명",
    "처분의견",
];

// ---------- 텍스트 유틸 ----------

pub fn one_line(v: &str) -> String {
    v.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 행정업무운영편람 표기법: YYYY. M. D.
pub fn fmt_official_date(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let digits: Vec<&str> = s.split(|c: char| !c.is_ascii_digit()).filter(|x| !x.is_empty()).collect();
    if digits.len() == 3 && digits[0].len() == 4 && s.starts_with(digits[0]) {
        let y = digits[0];
        let m: i64 = digits[1].parse().unwrap_or(0);
        let d: i64 = digits[2].parse().unwrap_or(0);
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            return format!("{y}. {m}. {d}.");
        }
    }
    if s.len() == 8 && s.chars().all(|c| c.is_ascii_digit()) {
        let y = &s[0..4];
        let m: i64 = s[4..6].parse().unwrap_or(0);
        let d: i64 = s[6..8].parse().unwrap_or(0);
        return format!("{y}. {m}. {d}.");
    }
    s.to_string()
}

/// 불용결정조서 날짜 표기: 양식 견본처럼 YYYY.MM.DD. (0 채움, ISO 타임스탬프 지원)
pub fn fmt_disposal_date(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .collect();
    if parts.len() >= 3 && parts[0].len() == 4 {
        let m: i64 = parts[1].parse().unwrap_or(0);
        let d: i64 = parts[2].parse().unwrap_or(0);
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            return format!("{}.{m:02}.{d:02}.", parts[0]);
        }
    }
    if s.len() == 8 && s.chars().all(|c| c.is_ascii_digit()) {
        let m: i64 = s[4..6].parse().unwrap_or(0);
        let d: i64 = s[6..8].parse().unwrap_or(0);
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            return format!("{}.{m:02}.{d:02}.", &s[0..4]);
        }
    }
    s.to_string()
}

fn decision_date(meta: &HwpxMeta) -> String {
    let d = fmt_disposal_date(&meta.date);
    if !d.is_empty() {
        return d;
    }
    chrono::Local::now().format("%Y.%m.%d.").to_string()
}

pub fn fmt_won(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

fn fmt_money(n: i64) -> String {
    if n == 0 {
        String::new()
    } else {
        fmt_won(n)
    }
}

fn esc_text(s: &str) -> String {
    // XML 1.0 금지 제어문자 제거 후 이스케이프
    let clean: String = s
        .chars()
        .filter(|&c| {
            matches!(c, '\t' | '\n' | '\r')
                || (c as u32 >= 0x20 && c as u32 != 0xFFFE && c as u32 != 0xFFFF)
        })
        .collect();
    clean
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn esc_attr(s: &str) -> String {
    esc_text(s).replace('"', "&quot;")
}

// ---------- 데이터 행 값 매핑 (15열) ----------

/// Asset + meta -> 불용결정조서 15열 값.
/// DB에 없는 열(사용용도)은 공란으로 두고 한글에서 기입한다.
/// 회계구분은 meta.account, 처분의견은 meta.opinion 우선(없으면 불용대상="폐기").
pub fn disposal_values(a: &Asset, meta: &HwpxMeta) -> [String; 15] {
    let qty = a.qty;
    let unit_price = if a.unit_price > 0 {
        a.unit_price
    } else if qty > 0 && a.acq_price > 0 {
        a.acq_price / qty
    } else {
        a.acq_price
    };
    let amount = if a.acq_price != 0 {
        a.acq_price
    } else {
        unit_price * qty.max(0)
    };
    let unit = {
        let u = one_line(&meta.unit);
        if u.is_empty() {
            "개".to_string()
        } else {
            u
        }
    };
    let opinion = {
        let o = one_line(&meta.opinion);
        if !o.is_empty() {
            o
        } else if a.status == STATUS_DISPOSAL {
            "폐기".to_string()
        } else {
            String::new()
        }
    };
    let item_condition = {
        let orig = one_line(&a.orig_status);
        let is_generic_active = orig.is_empty()
            || matches!(
                orig.as_str(),
                "보유" | "운용" | "운용중" | "사용중" | "정상" | "취득"
            );
        if a.status == STATUS_DISPOSAL {
            if is_generic_active {
                "불용".to_string()
            } else {
                orig
            }
        } else if !orig.is_empty() {
            orig
        } else {
            one_line(&a.status)
        }
    };
    let room = one_line(&a.effective_display_location());
    let org_clean = one_line(&meta.org);
    let custodian = match (org_clean.is_empty(), room.is_empty()) {
        (true, _) => room,
        (false, true) => org_clean,
        (false, false) => {
            if room.contains(&org_clean) {
                room
            } else if room.contains('(') {
                format!("{org_clean} {room}")
            } else {
                format!("{org_clean} ({room})")
            }
        }
    };
    [
        one_line(&a.asset_class_no),
        one_line(&a.item_name),
        one_line(&a.spec),
        unit,
        if qty > 0 { qty.to_string() } else { String::new() },
        fmt_money(unit_price),
        fmt_money(amount),
        fmt_disposal_date(&a.acq_date),
        item_condition,
        one_line(&meta.usage),
        one_line(&a.remark),
        decision_date(meta),
        one_line(&meta.account),
        custodian,
        opinion,
    ]
}

fn clean_dept_for_title(raw: &str) -> String {
    let mut s = one_line(raw);
    if let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        // 중첩 괄호 균형이 깨지지 않는 경우에만 바깥 괄호 한 쌍 제거
        let mut depth = 0i32;
        let mut ok = true;
        for ch in inner.chars() {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth < 0 {
                    ok = false;
                    break;
                }
            }
        }
        if ok && depth == 0 {
            s = inner.trim().to_string();
        }
    }
    s
}

fn disposal_title(meta: &HwpxMeta) -> String {
    let custom = one_line(&meta.title);
    if !custom.is_empty() {
        return custom;
    }
    let d = clean_dept_for_title(&meta.dept);
    if d.is_empty() {
        "불용결정조서".to_string()
    } else {
        format!("불용결정조서({d})")
    }
}

// ---------- XML 문자열 수술 유틸 ----------

/// 속성 이름의 경계(공백 뒤)를 확인해 `key="` 값 구간을 찾는다.
fn find_attr_value_span(tag: &str, key: &str) -> Option<(usize, usize)> {
    let pat = format!("{key}=\"");
    let mut search_from = 0usize;
    while let Some(rel) = tag[search_from..].find(&pat) {
        let pos = search_from + rel;
        let boundary_ok = pos == 0
            || tag[..pos]
                .chars()
                .next_back()
                .map(|c| c.is_ascii_whitespace())
                .unwrap_or(false);
        if boundary_ok {
            let val_start = pos + pat.len();
            if let Some(val_end_rel) = tag[val_start..].find('"') {
                return Some((val_start, val_start + val_end_rel));
            }
            return None;
        }
        search_from = pos + pat.len();
    }
    None
}

/// 시작 태그 문자열 안에서 attrs를 교체/삽입한다 (값에 '>'가 없는 전제).
fn set_attrs_in_tag(tag: &str, attrs: &[(&str, &str)]) -> String {
    let mut out = tag.to_string();
    for (key, val) in attrs {
        if let Some((val_start, val_end)) = find_attr_value_span(&out, key) {
            out.replace_range(val_start..val_end, &esc_attr(val));
            continue;
        }
        let insert_at = if out.ends_with("/>") {
            out.len() - 2
        } else if out.ends_with('>') {
            out.len() - 1
        } else {
            out.len()
        };
        out.insert_str(insert_at, &format!(" {key}=\"{}\"", esc_attr(val)));
    }
    out
}

/// XML 문자열에서 `<tag ...>` 시작 태그(태그명 경계 일치)를 찾아 attrs를 바꾼다.
fn set_tag_attrs(xml: &str, tag: &str, attrs: &[(&str, &str)]) -> String {
    let needle = format!("<{tag}");
    let mut search_from = 0usize;
    let start = loop {
        let Some(rel) = xml[search_from..].find(&needle) else {
            return xml.to_string();
        };
        let pos = search_from + rel;
        let after = xml[pos + needle.len()..].chars().next();
        if matches!(after, Some(' ' | '\t' | '\n' | '\r' | '>' | '/')) {
            break pos;
        }
        search_from = pos + needle.len();
    };
    let Some(end_rel) = xml[start..].find('>') else {
        return xml.to_string();
    };
    let old_tag = xml[start..start + end_rel + 1].to_string();
    let new_tag = set_attrs_in_tag(&old_tag, attrs);
    let mut out = String::with_capacity(xml.len());
    out.push_str(&xml[..start]);
    out.push_str(&new_tag);
    out.push_str(&xml[start + end_rel + 1..]);
    out
}

/// 태그 문자열에서 attr 값 추출 (없으면 None).
fn attr_in_tag(tag: &str, key: &str) -> Option<String> {
    let (s, e) = find_attr_value_span(tag, key)?;
    Some(tag[s..e].to_string())
}

/// `<tag ...>` 시작 태그 전체 문자열 (pos부터 '>'까지).
fn start_tag_at(s: &str, pos: usize) -> &str {
    match s[pos..].find('>') {
        Some(e) => &s[pos..pos + e + 1],
        None => &s[pos..],
    }
}

/// 첫 번째 셀의 cellSz height (헤더 행 높이 계산용).
fn first_cell_height(tr_xml: &str) -> i64 {
    if let Some(pos) = tr_xml.find("<hp:cellSz") {
        let tag = start_tag_at(tr_xml, pos);
        if let Some(h) = attr_in_tag(tag, "height") {
            return h.parse().unwrap_or(0);
        }
    }
    0
}

/// 첫 번째 셀의 rowSpan 값 (없으면 1).
fn first_cell_rowspan(tr_xml: &str) -> i64 {
    if let Some(pos) = tr_xml.find("<hp:cellSpan") {
        let tag = start_tag_at(tr_xml, pos);
        if let Some(rs) = attr_in_tag(tag, "rowSpan") {
            return rs.parse().unwrap_or(1);
        }
    }
    1
}

/// 2단 표 헤더의 실제 높이 계산.
/// 첫 행 첫 셀이 rowSpan="2"로 두 행을 병합하면 그 셀 높이가 곧 전체 헤더 높이다.
fn header_rows_height(row0: &str, row1: &str) -> i64 {
    let h0 = first_cell_height(row0);
    if first_cell_rowspan(row0) >= 2 && h0 > 0 {
        h0
    } else {
        h0 + first_cell_height(row1)
    }
}

/// `<hp:tr>` 또는 `<hp:tr ...>` 시작 위치를 찾는다.
fn find_tr_open(s: &str) -> Option<usize> {
    let mut search_from = 0usize;
    while let Some(rel) = s[search_from..].find("<hp:tr") {
        let pos = search_from + rel;
        let next = s[pos + 6..].chars().next();
        if matches!(next, Some('>' | ' ' | '\t' | '\n' | '\r')) {
            return Some(pos);
        }
        search_from = pos + 6;
    }
    None
}

/// 표의 `<hp:tr ...>...</hp:tr>` 들을 `</hp:tbl>` 경계까지만 순서대로 추출한다.
fn extract_trs(section: &str, from: usize) -> Vec<String> {
    let mut out = Vec::new();
    let tail_all = &section[from..];
    let limit = tail_all.find("</hp:tbl>").unwrap_or(tail_all.len());
    let mut rest = &tail_all[..limit];
    loop {
        let Some(s) = find_tr_open(rest) else { break };
        let tail = &rest[s..];
        let Some(e) = tail.find("</hp:tr>") else { break };
        out.push(tail[..e + 8].to_string());
        rest = &tail[e + 8..];
    }
    out
}

struct CellTpl {
    width: i64,
    border: String,
    para_pr: String,
    char_pr: String,
}

/// 템플릿 데이터 행(3번째 tr)에서 열별 너비·테두리·문단/글자 스타일을 읽는다.
fn parse_data_cells(tr_xml: &str) -> Vec<CellTpl> {
    let mut cells = Vec::new();
    let mut rest = tr_xml;
    loop {
        let Some(s) = rest.find("<hp:tc") else { break };
        let tail = &rest[s..];
        let Some(e) = tail.find("</hp:tc>") else { break };
        let seg = &tail[..e + "</hp:tc>".len()];
        let tc_tag = start_tag_at(seg, 0);
        let border = attr_in_tag(tc_tag, "borderFillIDRef").unwrap_or_else(|| "3".into());
        let width = seg
            .find("<hp:cellSz")
            .and_then(|p| attr_in_tag(start_tag_at(seg, p), "width"))
            .and_then(|w| w.parse::<i64>().ok())
            .unwrap_or(0);
        let para_pr = seg
            .find("<hp:p ")
            .and_then(|p| attr_in_tag(start_tag_at(seg, p), "paraPrIDRef"))
            .unwrap_or_else(|| "0".into());
        let char_pr = seg
            .find("<hp:run")
            .and_then(|p| attr_in_tag(start_tag_at(seg, p), "charPrIDRef"))
            .unwrap_or_else(|| "9".into());
        cells.push(CellTpl {
            width,
            border,
            para_pr,
            char_pr,
        });
        rest = &tail[e + "</hp:tc>".len()..];
    }
    cells
}

/// 양식 XML 구간(제목·머리말·꼬리말 등)에서 하드코딩된 학교명/기관명·금액단위 문구를
/// 사용자가 편집한 meta 값으로 치환한다.
fn replace_template_school_and_meta(xml: &str, meta: &HwpxMeta) -> String {
    let mut out = xml.to_string();
    let org = one_line(&meta.org);
    if !org.is_empty() {
        let org_esc = esc_text(&org);
        let custom_from = one_line(&meta.replace_from);
        if !custom_from.is_empty() {
            out = out.replace(&esc_text(&custom_from), &org_esc);
        }
        // 기존 양식에 하드코딩될 수 있는 학교명/플레이스홀더 일괄 치환
        for pat in [
            "인천광역시교육청 미추홀학교",
            "인천광역시교육청미추홀학교",
            "미추홀학교",
            "{{학교명}}",
            "{{기관명}}",
        ] {
            if out.contains(pat) {
                out = out.replace(pat, &org_esc);
            }
        }
    }
    let amount_unit = one_line(&meta.amount_unit);
    if !amount_unit.is_empty() {
        let au_esc = esc_text(&amount_unit);
        if let Some(pos) = out.find("금액단위") {
            if let Some(ts) = out[..pos].rfind("<hp:t>") {
                if let Some(te_rel) = out[pos..].find("</hp:t>") {
                    let cur = &out[ts + 6..pos + te_rel];
                    if one_line(cur) != amount_unit {
                        out.replace_range(ts + 6..pos + te_rel, &au_esc);
                    }
                }
            }
        }
    }
    out
}

/// 양식 prefix(제목 문단 포함)에서 제목·학교명·금액단위 텍스트를 meta 값으로 교체한다.
fn replace_template_title(prefix: &str, meta: &HwpxMeta) -> String {
    let mut out = replace_template_school_and_meta(prefix, meta);
    let custom_title = one_line(&meta.title);
    let d = clean_dept_for_title(&meta.dept);
    if custom_title.is_empty() && d.is_empty() {
        return out;
    }
    let title = disposal_title(meta);
    if let Some(pos) = out.find("불용결정조서") {
        if let Some(ts) = out[..pos].rfind("<hp:t>") {
            if let Some(te_rel) = out[pos..].find("</hp:t>") {
                out.replace_range(ts + 6..pos + te_rel, &esc_text(&title));
                return out;
            }
        }
    }
    out
}

/// 양식 기본 제목 텍스트 (미리보기·dept 없을 때용).
fn template_title_text(prefix: &str) -> String {
    if let Some(pos) = prefix.find("불용결정조서") {
        if let Some(ts) = prefix[..pos].rfind("<hp:t>") {
            let start = ts + 6;
            if let Some(te_rel) = prefix[start..].find("</hp:t>") {
                let t = &prefix[start..start + te_rel];
                if !t.trim().is_empty() {
                    return t.trim().to_string();
                }
            }
        }
    }
    "불용결정조서".to_string()
}

// ---------- 본문 요소 빌더 ----------

fn text_para(char_pr: &str, para_pr: &str, text: &str) -> String {
    format!(
        "<hp:p id=\"{}\" paraPrIDRef=\"{}\" styleIDRef=\"0\" pageBreak=\"0\" columnBreak=\"0\" merged=\"0\">\
         <hp:run charPrIDRef=\"{}\"><hp:t>{}</hp:t></hp:run></hp:p>",
        uid(),
        esc_attr(para_pr),
        esc_attr(char_pr),
        esc_text(text)
    )
}

fn make_cell(
    border_fill_id: &str,
    col_addr: usize,
    row_addr: usize,
    width: i64,
    height: i64,
    paras_xml: &[String],
) -> String {
    let mut s = format!(
        "<hp:tc name=\"\" header=\"0\" hasMargin=\"0\" protect=\"0\" editable=\"0\" dirty=\"0\" borderFillIDRef=\"{}\">\
         <hp:subList id=\"\" textDirection=\"HORIZONTAL\" lineWrap=\"BREAK\" vertAlign=\"CENTER\" linkListIDRef=\"0\" linkListNextIDRef=\"0\" textWidth=\"0\" textHeight=\"0\" hasTextRef=\"0\" hasNumRef=\"0\">",
        esc_attr(border_fill_id)
    );
    for p in paras_xml {
        s.push_str(p);
    }
    s.push_str(&format!(
        "</hp:subList>\
         <hp:cellAddr colAddr=\"{col_addr}\" rowAddr=\"{row_addr}\"/>\
         <hp:cellSpan colSpan=\"1\" rowSpan=\"1\"/>\
         <hp:cellSz width=\"{width}\" height=\"{height}\"/>\
         <hp:cellMargin left=\"141\" right=\"141\" top=\"141\" bottom=\"141\"/>\
         </hp:tc>"
    ));
    s
}

/// 데이터 행 높이 추정: 열 너비 기준 줄 수 × 줄높이 (잘림 방지 위해 넉넉히).
fn estimate_row_height(values: &[String; 15], tpl: &[CellTpl]) -> i64 {
    let mut max_lines: i64 = 1;
    for (i, v) in values.iter().enumerate() {
        let width = tpl.get(i).map(|c| c.width).unwrap_or(4000);
        if v.is_empty() {
            continue;
        }
        // 한글·전각 ≈ 1.0, 영숫자 ≈ 0.55, 공백 ≈ 0.35 로 환산한 유효 길이
        let eff: f64 = v
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    0.55
                } else if c == ' ' {
                    0.35
                } else {
                    1.0
                }
            })
            .sum();
        let cpl = ((width as f64) / 950.0).max(2.0);
        let lines = (eff / cpl).ceil().max(1.0) as i64;
        max_lines = max_lines.max(lines);
    }
    (max_lines * 1650 + 800).max(2200)
}

// ---------- ZIP 패키지 ----------

const MAX_ZIP_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

fn read_zip_entries(bytes: &[u8]) -> CoreResult<Vec<(String, Vec<u8>)>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for i in 0..zip.len() {
        let f = zip.by_index(i)?;
        if f.is_dir() {
            continue;
        }
        let name = f.name().to_string();
        let mut buf = Vec::new();
        f.take(MAX_ZIP_ENTRY_BYTES + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 > MAX_ZIP_ENTRY_BYTES {
            return Err(CoreError::Hwpx(format!(
                "양식 항목 '{name}' 크기가 허용 한도(32MB)를 초과했습니다."
            )));
        }
        total = total.saturating_add(buf.len() as u64);
        if total > MAX_ZIP_TOTAL_BYTES {
            return Err(CoreError::Hwpx(
                "양식 압축 해제 총 크기가 허용 한도(64MB)를 초과했습니다.".into(),
            ));
        }
        out.push((name, buf));
    }
    Ok(out)
}

fn entry<'a>(entries: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    entries.iter().find(|(n, _)| n == name).map(|(_, b)| b.as_slice())
}

fn update_hpf(hpf_xml: &str, image_ids: &[String]) -> String {
    let mut out = String::with_capacity(hpf_xml.len());
    let mut rest = hpf_xml;
    loop {
        match rest.find("<opf:item") {
            Some(start) => {
                out.push_str(&rest[..start]);
                let tail = &rest[start..];
                let (item_xml, item_len) = if let Some(end) = tail.find("/>") {
                    (&tail[..end + 2], end + 2)
                } else if let Some(end) = tail.find("</opf:item>") {
                    (&tail[..end + 11], end + 11)
                } else {
                    (tail, tail.len())
                };
                if !item_xml.contains("BinData/") && !item_xml.contains("Preview/PrvImage.png") {
                    out.push_str(item_xml);
                }
                rest = &tail[item_len..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    let mut items = String::new();
    for id in image_ids {
        items.push_str(&format!(
            "<opf:item id=\"{}\" href=\"BinData/{}.jpg\" media-type=\"image/jpeg\" isEmbeded=\"1\"/>",
            esc_attr(id),
            esc_attr(id)
        ));
    }
    if let Some(pos) = out.find("</opf:manifest>") {
        out.insert_str(pos, &items);
    }
    out
}

// ---------- 본문 조립 ----------

/// 양식 바이트 + 행 데이터 -> 완성 불용결정조서 HWPX 바이트 (단일 파일, 분할 전)
pub fn build_hwpx_bytes(
    template_bytes: &[u8],
    rows: &[HwpxRow],
    meta: &HwpxMeta,
) -> CoreResult<Vec<u8>> {
    let entries = read_zip_entries(template_bytes)?;
    let header_xml = entry(&entries, "Contents/header.xml")
        .map(|b| String::from_utf8_lossy(b).to_string())
        .ok_or_else(|| CoreError::Hwpx("양식에 Contents/header.xml이 없습니다.".into()))?;
    let tpl_section = entry(&entries, "Contents/section0.xml")
        .map(|b| String::from_utf8_lossy(b).to_string())
        .ok_or_else(|| CoreError::Hwpx("양식에 Contents/section0.xml이 없습니다.".into()))?;
    let tpl_hpf = entry(&entries, "Contents/content.hpf")
        .map(|b| String::from_utf8_lossy(b).to_string())
        .ok_or_else(|| CoreError::Hwpx("양식에 Contents/content.hpf가 없습니다.".into()))?;

    // 루트 시작 태그 재사용 (XML 선언은 본문 조립 시 한 번만 붙인다)
    let root_start = tpl_section.find("<hs:sec").ok_or_else(|| {
        CoreError::Hwpx("양식 section0.xml 루트(hs:sec)를 찾지 못했습니다.".into())
    })?;
    let root_end = tpl_section[root_start..]
        .find('>')
        .map(|e| root_start + e + 1)
        .ok_or_else(|| CoreError::Hwpx("section0.xml 루트 태그 손상".into()))?;
    let root_open = tpl_section[root_start..root_end].to_string();

    // 표 위치와 그 앞 문단들(제목·금액단위), 표 문단 머리
    let tbl_start = tpl_section.find("<hp:tbl").ok_or_else(|| {
        CoreError::Hwpx("양식에 표(hp:tbl)가 없습니다. 불용결정조서 양식을 사용하세요.".into())
    })?;
    let table_para_start = tpl_section[..tbl_start].rfind("<hp:p ").ok_or_else(|| {
        CoreError::Hwpx("양식에서 표 문단을 찾지 못했습니다.".into())
    })?;
    let prefix_tpl = &tpl_section[root_end..table_para_start];
    let title_tpl = template_title_text(prefix_tpl);
    let prefix = replace_template_title(prefix_tpl, meta);
    let table_para_head = &tpl_section[table_para_start..tbl_start];

    let tr_start_rel = find_tr_open(&tpl_section[tbl_start..]).ok_or_else(|| {
        CoreError::Hwpx("양식 표 행(hp:tr)을 찾지 못했습니다.".into())
    })?;
    let tr_start = tbl_start + tr_start_rel;
    let tbl_head_tpl = &tpl_section[tbl_start..tr_start];
    let trs = extract_trs(&tpl_section, tr_start);
    if trs.len() < 3 {
        return Err(CoreError::Hwpx(
            "불용결정조서 양식이 아닙니다 (헤더 2행 + 데이터 행이 필요합니다). assets/의 불용양식을 사용하세요."
                .into(),
        ));
    }
    if !trs[0].contains("장부가액") || !trs[0].contains("정부물품") {
        return Err(CoreError::Hwpx(
            "불용결정조서(15열) 양식이 아닙니다. assets/의 불용결정조서 양식을 사용하세요.".into(),
        ));
    }
    let cell_tpls = parse_data_cells(&trs[2]);
    if cell_tpls.len() != 15 {
        return Err(CoreError::Hwpx(format!(
            "양식 데이터 행 열 수가 {}개입니다 (15열 불용결정조서 양식이 필요합니다).",
            cell_tpls.len()
        )));
    }
    let header_h = header_rows_height(&trs[0], &trs[1]);

    // 데이터 행 값·높이
    let all_values: Vec<[String; 15]> =
        rows.iter().map(|r| disposal_values(&r.asset, meta)).collect();
    let data_hs: Vec<i64> = all_values
        .iter()
        .map(|v| estimate_row_height(v, &cell_tpls))
        .collect();
    let tbl_h = header_h + data_hs.iter().sum::<i64>();

    let mut tbl_head = set_tag_attrs(
        tbl_head_tpl,
        "hp:tbl",
        &[("rowCnt", &(rows.len() + 2).to_string())],
    );
    tbl_head = set_tag_attrs(&tbl_head, "hp:sz", &[("height", &tbl_h.to_string())]);

    // 표 뒤 빈 문단들(양식 그대로, 학교명 치환 적용)
    let suffix = match tpl_section.find("</hp:tbl>") {
        Some(p) => {
            let after = &tpl_section[p + "</hp:tbl>".len()..];
            let raw = match after.find("</hs:sec>") {
                Some(e) => after[..e].to_string(),
                None => String::new(),
            };
            replace_template_school_and_meta(&raw, meta)
        }
        None => String::new(),
    };

    // 본문 조립
    let mut body = String::with_capacity(1 << 20);
    body.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\" ?>");
    body.push_str(&root_open);
    body.push_str(&prefix);
    body.push_str(table_para_head);
    body.push_str(&tbl_head);
    // 헤더 2행 verbatim (장부가액 병합·linesegarray 포함 그대로)
    body.push_str(&trs[0]);
    body.push_str(&trs[1]);
    // 데이터 행
    for (ri, values) in all_values.iter().enumerate() {
        let h = data_hs[ri];
        body.push_str("<hp:tr>");
        for (ci, tpl) in cell_tpls.iter().enumerate() {
            let p = text_para(&tpl.char_pr, &tpl.para_pr, &values[ci]);
            body.push_str(&make_cell(&tpl.border, ci, ri + 2, tpl.width, h, &[p]));
        }
        body.push_str("</hp:tr>");
    }
    body.push_str("</hp:tbl>");
    body.push_str(&suffix);
    body.push_str("</hs:sec>");

    let hpf_out = update_hpf(&tpl_hpf, &[]);
    let title_display = {
        if !meta.title.trim().is_empty() || !meta.dept.trim().is_empty() {
            disposal_title(meta)
        } else {
            title_tpl.clone()
        }
    };
    let amount_unit_display = {
        let u = one_line(&meta.amount_unit);
        if u.is_empty() {
            "(금액단위 : 원)".to_string()
        } else {
            u
        }
    };
    let mut prv_lines: Vec<String> = vec![
        title_display.clone(),
        amount_unit_display,
        format!(
            "<{}>",
            [
                "정부물품 분류번호",
                "품명",
                "규격",
                "단위",
                "수량",
                "장부가액(단가)",
                "장부가액(금액)",
                "취득일자",
                "물품상태",
                "사용용도",
                "불용사유",
                "불용결정일자",
                "회계구분",
                "보관기관명",
                "처분의견",
            ]
            .join("><")
        ),
    ];
    for v in all_values.iter().take(10) {
        prv_lines.push(format!("<{}>", v.join("><")));
    }
    let prv_text = prv_lines.join("\r\n");

    // 패키지 재조립 (mimetype 첫 엔트리 + STORE) — 헤더 XML은 양식 그대로 사용
    let cursor = Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    let stored = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    let deflated = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer.start_file("mimetype", stored)?;
    writer.write_all(b"application/hwp+zip")?;

    let replaced: Vec<(&str, &[u8])> = vec![
        ("Contents/header.xml", header_xml.as_bytes()),
        ("Contents/section0.xml", body.as_bytes()),
        ("Contents/content.hpf", hpf_out.as_bytes()),
        ("Preview/PrvText.txt", prv_text.as_bytes()),
    ];
    let order = [
        "version.xml",
        "Contents/header.xml",
        "Contents/section0.xml",
        "Contents/content.hpf",
        "settings.xml",
        "META-INF/container.xml",
        "META-INF/manifest.xml",
        "META-INF/container.rdf",
        "Preview/PrvText.txt",
    ];
    let mut written: Vec<String> = vec!["mimetype".into()];
    for name in order {
        if let Some((_, bytes)) = replaced.iter().find(|(n, _)| *n == name) {
            writer.start_file(name, deflated)?;
            writer.write_all(bytes)?;
            written.push(name.to_string());
        } else if let Some(bytes) = entry(&entries, name) {
            writer.start_file(name, deflated)?;
            writer.write_all(bytes)?;
            written.push(name.to_string());
        }
    }
    for (name, bytes) in &entries {
        if written.contains(name) || name.starts_with("BinData/") || name == "Preview/PrvImage.png" {
            continue;
        }
        writer.start_file(name, deflated)?;
        writer.write_all(bytes)?;
        written.push(name.clone());
    }
    Ok(writer.finish()?.into_inner())
}

/// DB에서 조건에 맞는 행을 모아 HWPX 행으로 변환한다.
/// - `workers`: Some(&[...]) 이면 해당 교사들이 작업한 물품만 포함
///   (`"__unworked__"`는 미작업, `"__unattributed__"`는 교사명 미기록 기존 작업 포함).
/// - `asset_nos`: Some(&[...]) 이면 지정된 관리번호 목록에 포함된 물품만 정확히 추출.
/// 사진 BLOB은 읽지 않는다. `photo_only`는 사진 보유 여부로만 거른다(개수 조회).
pub fn collect_rows_filtered(
    db: &Db,
    mode: &HwpxMode,
    photo_only: bool,
    workers: Option<&[String]>,
    asset_nos: Option<&[String]>,
) -> CoreResult<Vec<HwpxRow>> {
    let mut assets = db.all_assets()?;

    if let Some(selected_nos) = asset_nos {
        let set: std::collections::HashSet<&str> =
            selected_nos.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        if set.is_empty() {
            return Ok(Vec::new());
        }
        assets.retain(|a| set.contains(a.asset_manage_no.as_str()));
        return Ok(assets.into_iter().map(|asset| HwpxRow { asset }).collect());
    }

    match mode {
        HwpxMode::Disposal => assets.retain(|a| a.status == "불용대상"),
        HwpxMode::Done => assets.retain(|a| a.status != "미확인"),
        HwpxMode::Unchecked => assets.retain(|a| a.status == "미확인"),
        HwpxMode::Location(loc) => {
            if !loc.is_empty() {
                let (q_no, q_name) = parse_room_parts(loc);
                assets.retain(|a| {
                    if !q_no.is_empty() && q_name.is_empty() {
                        a.room_no == q_no
                            || a.actual_room_no == q_no
                            || a.location == *loc
                            || a.actual_location == *loc
                    } else {
                        let (l_no, l_name) = parse_room_parts(&a.location);
                        let (al_no, al_name) = parse_room_parts(&a.actual_location);
                        (l_no == q_no && l_name == q_name)
                            || (al_no == q_no && al_name == q_name)
                            || a.location == *loc
                            || a.actual_location == *loc
                    }
                })
            }
        }
        HwpxMode::All => {}
    }

    let need_counts = photo_only || workers.is_some();
    let counts = if need_counts {
        let nos: Vec<String> = assets.iter().map(|a| a.asset_manage_no.clone()).collect();
        db.photo_counts_for(&nos)?
    } else {
        std::collections::HashMap::new()
    };

    if photo_only {
        assets.retain(|a| counts.get(&a.asset_manage_no).copied().unwrap_or(0) > 0);
    }

    if let Some(worker_filter) = workers {
        let allow: std::collections::HashSet<&str> = worker_filter
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if allow.is_empty() {
            return Ok(Vec::new());
        }
        let allow_unworked = allow.contains("__unworked__");
        let allow_unattr = allow.contains("__unattributed__");
        let nos: Vec<String> = assets.iter().map(|a| a.asset_manage_no.clone()).collect();
        let workers_map = db.asset_workers_for(&nos)?;
        assets.retain(|a| {
            let ws = workers_map.get(&a.asset_manage_no);
            let has_named = ws.is_some_and(|v| !v.is_empty());
            if has_named {
                ws.unwrap().iter().any(|w| allow.contains(w.as_str()))
            } else {
                let pc = counts.get(&a.asset_manage_no).copied().unwrap_or(0);
                let has_work = a.status != crate::model::STATUS_UNCHECKED
                    || pc > 0
                    || !a.actual_location.trim().is_empty()
                    || !a.remark.trim().is_empty();
                if has_work {
                    allow_unattr
                } else {
                    allow_unworked
                }
            }
        });
    }

    Ok(assets.into_iter().map(|asset| HwpxRow { asset }).collect())
}

/// DB에서 대상 행을 모아 HWPX 행으로 변환한다.
/// 사진 BLOB은 읽지 않는다. `photo_only`는 사진 보유 여부로만 거른다(개수 조회).
pub fn collect_rows(db: &Db, mode: &HwpxMode, photo_only: bool) -> CoreResult<Vec<HwpxRow>> {
    collect_rows_filtered(db, mode, photo_only, None, None)
}

/// 이미 수집된 행 슬라이스를 100건 단위로 분할해 (파일명, 바이트) 목록으로 만든다.
pub fn generate_hwpx_files_from_rows(
    template_bytes: &[u8],
    rows: &[HwpxRow],
    meta: &HwpxMeta,
) -> CoreResult<Vec<(String, Vec<u8>)>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let stamp = chrono::Local::now().format("%Y%m%d").to_string();
    let chunks: Vec<&[HwpxRow]> = rows.chunks(HWPX_CHUNK).collect();
    let mut out = Vec::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let bytes = build_hwpx_bytes(template_bytes, chunk, meta)?;
        let name = if chunks.len() > 1 {
            format!("불용결정조서_{stamp}_{}of{}.hwpx", i + 1, chunks.len())
        } else {
            format!("불용결정조서_{stamp}.hwpx")
        };
        out.push((name, bytes));
    }
    Ok(out)
}

/// DB -> (파일명, 바이트) 목록. 100건 단위 분할 포함.
pub fn generate_hwpx_files(
    db: &Db,
    template_bytes: &[u8],
    mode: &HwpxMode,
    photo_only: bool,
    meta: &HwpxMeta,
) -> CoreResult<Vec<(String, Vec<u8>)>> {
    let rows = collect_rows(db, mode, photo_only)?;
    generate_hwpx_files_from_rows(template_bytes, &rows, meta)
}

/// 폴더에 파일들을 쓴다. 반환: 쓴 파일 경로 목록.
pub fn write_hwpx_files(
    db: &Db,
    template_path: &Path,
    out_dir: &Path,
    mode: &HwpxMode,
    photo_only: bool,
    meta: &HwpxMeta,
) -> CoreResult<Vec<String>> {
    let template_bytes = std::fs::read(template_path)
        .map_err(|e| CoreError::Hwpx(format!("양식 읽기 실패 {}: {e}", template_path.display())))?;
    let files = generate_hwpx_files(db, &template_bytes, mode, photo_only, meta)?;
    if !out_dir.as_os_str().is_empty() {
        std::fs::create_dir_all(out_dir)?;
    }
    let mut written = Vec::new();
    for (name, bytes) in &files {
        let p = out_dir.join(name);
        std::fs::write(&p, bytes)?;
        written.push(p.to_string_lossy().to_string());
    }
    Ok(written)
}

/// 여러 개로 분할된 HWPX 파일(100건 초과 시)을 웹 다운로드용 단일 ZIP 바이트로 묶는다.
pub fn pack_hwpx_zip(files: &[(String, Vec<u8>)]) -> CoreResult<Vec<u8>> {
    let mut cur = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut cur);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in files {
            zw.start_file(name, opts)
                .map_err(|e| CoreError::Hwpx(format!("ZIP 항목 생성 실패: {e}")))?;
            zw.write_all(bytes)
                .map_err(|e| CoreError::Hwpx(format!("ZIP 쓰기 실패: {e}")))?;
        }
        zw.finish()
            .map_err(|e| CoreError::Hwpx(format!("ZIP 마무리 실패: {e}")))?;
    }
    Ok(cur.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::STATUS_DISPOSAL;

    #[test]
    fn date_and_won_format() {
        assert_eq!(fmt_official_date("2026-12-11"), "2026. 12. 11.");
        assert_eq!(fmt_official_date("20251205"), "2025. 12. 5.");
        assert_eq!(fmt_official_date(""), "");
        assert_eq!(fmt_won(1234567), "1,234,567");
        assert_eq!(fmt_won(0), "0");
        // 불용결정조서 표기: 0 채움
        assert_eq!(fmt_disposal_date("2011-02-10"), "2011.02.10.");
        assert_eq!(fmt_disposal_date("2011.2.1."), "2011.02.01.");
        assert_eq!(fmt_disposal_date("20110210"), "2011.02.10.");
        assert_eq!(fmt_disposal_date(""), "");
    }

    #[test]
    fn disposal_values_mapping() {
        let a = Asset {
            asset_manage_no: "24131501-21828380-20110210-1".into(),
            asset_class_no: "24131501-21828380".into(),
            item_name: "냉장냉동겸용장치".into(),
            spec: "냉장고, 삼성전자, SR512YC, 505L".into(),
            acq_date: "2011-02-10".into(),
            acq_price: 1189640,
            qty: 2,
            unit_price: 0, // 단가 없음 -> 금액/수량으로 도출
            location: "305 직업준비실1".into(),
            actual_location: String::new(),
            status: STATUS_DISPOSAL.into(),
            remark: "노후화 및 고장".into(),
            orig_status: "폐품".into(),
            ..Default::default()
        };
        let meta = HwpxMeta {
            date: "2025-12-16".into(),
            dept: "직업부".into(),
            account: "교육비특별회계".into(),
            ..Default::default()
        };
        let v = disposal_values(&a, &meta);
        assert_eq!(v[0], "24131501-21828380");
        assert_eq!(v[1], "냉장냉동겸용장치");
        assert_eq!(v[3], "개"); // 단위 기본값
        assert_eq!(v[4], "2");
        assert_eq!(v[5], "594,820"); // 단가 = 1,189,640 / 2
        assert_eq!(v[6], "1,189,640"); // 금액
        assert_eq!(v[7], "2011.02.10.");
        assert_eq!(v[8], "폐품"); // 대장 진행상태 우선
        assert_eq!(v[9], ""); // 사용용도 공란
        assert_eq!(v[10], "노후화 및 고장");
        assert_eq!(v[11], "2025.12.16.");
        assert_eq!(v[12], "교육비특별회계");
        assert_eq!(v[13], "305 (직업준비실1)");
        assert_eq!(v[14], "폐기"); // 불용대상 기본 처분의견
        assert_eq!(disposal_title(&meta), "불용결정조서(직업부)");

        // 대장 상태가 "보유"인 물품을 불용대상으로 바꾼 경우 "불용"으로 출력되어야 한다
        let mut active = a.clone();
        active.orig_status = "보유".into();
        assert_eq!(disposal_values(&active, &meta)[8], "불용");

        // ISO 날짜 및 중첩 괄호 부서명 처리
        assert_eq!(fmt_disposal_date("2024-01-15T00:00:00"), "2024.01.15.");
        let nested_meta = HwpxMeta {
            dept: "직업부(본관)".into(),
            ..meta.clone()
        };
        assert_eq!(disposal_title(&nested_meta), "불용결정조서(직업부(본관))");

        // 학교명/제목/사용용도 편집 및 미추홀학교 양식 치환 검증
        let school_meta = HwpxMeta {
            org: "행복초등학교".into(),
            title: "행복초등학교 불용결정조서(행정실)".into(),
            usage: "교육실습용".into(),
            amount_unit: "(금액단위 : 천원)".into(),
            ..meta
        };
        let v_school = disposal_values(&a, &school_meta);
        assert_eq!(v_school[9], "교육실습용");
        assert_eq!(v_school[13], "행복초등학교 305 (직업준비실1)");
        assert_eq!(disposal_title(&school_meta), "행복초등학교 불용결정조서(행정실)");
        let replaced = replace_template_title(
            "<hp:t>인천광역시교육청 미추홀학교</hp:t><hp:t>불용결정조서(직업부)</hp:t><hp:t>(금액단위 : 원)</hp:t>",
            &school_meta,
        );
        assert!(replaced.contains("행복초등학교"));
        assert!(!replaced.contains("미추홀학교"));
        assert!(replaced.contains("행복초등학교 불용결정조서(행정실)"));
        assert!(replaced.contains("(금액단위 : 천원)"));
    }

    #[test]
    fn hpf_update_removes_old_bidata() {
        let hpf = "<opf:manifest><opf:item id=\"header\" href=\"Contents/header.xml\"/>\
                   <opf:item id=\"image9\" href=\"BinData/image9.jpg\" media-type=\"image/jpeg\" isEmbeded=\"1\"/>\
                   </opf:manifest>";
        let out = update_hpf(hpf, &["image1".into()]);
        assert!(out.contains("BinData/image1.jpg"));
        assert!(!out.contains("image9"));
        assert!(out.contains("Contents/header.xml"));
    }

    #[test]
    fn builds_from_bundled_template_with_exact_header_height() {
        let tpl_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/불용결정조서(직업부).hwpx.hwpx");
        let tpl_bytes = std::fs::read(&tpl_path).expect("assets template exists");
        let row = HwpxRow {
            asset: Asset {
                asset_manage_no: "24131501-21828380-20110210-1".into(),
                asset_class_no: "24131501-21828380".into(),
                item_name: "냉장냉동겸용장치".into(),
                spec: "냉장고, 삼성전자, SR512YC, 505L".into(),
                acq_date: "2011-02-10".into(),
                acq_price: 594_820,
                qty: 1,
                unit_price: 594_820,
                location: "305 직업준비실1".into(),
                status: STATUS_DISPOSAL.into(),
                orig_status: "폐품".into(),
                remark: "노후화 및 고장".into(),
                ..Default::default()
            },
        };
        let meta = HwpxMeta {
            date: "2025-12-16".into(),
            usage: "외식직무물품보관".into(),
            account: "교육비특별회계".into(),
            amount_unit: "(금액단위 : 원)".into(),
            ..Default::default()
        };
        let out = build_hwpx_bytes(&tpl_bytes, &[row], &meta).expect("build ok");
        let mut zip = zip::ZipArchive::new(Cursor::new(&out)).unwrap();
        assert_eq!(zip.by_index(0).unwrap().name(), "mimetype");
        assert!(zip.by_name("BinData/image1.jpg").is_err());

        let mut section = String::new();
        zip.by_name("Contents/section0.xml")
            .unwrap()
            .read_to_string(&mut section)
            .unwrap();
        assert_eq!(section.matches("<?xml").count(), 1);
        assert!(section.contains("불용결정조서(직업부)"));
        assert!(section.contains("                                    (금액단위 : 원) "));
        assert!(section.contains("rowCnt=\"3\""));
        assert!(section.contains("width=\"75077\""));
        assert!(section.contains("24131501-21828380"));
        assert!(section.contains("냉장냉동겸용장치"));
        assert!(section.contains("594,820"));
        assert!(section.contains("2011.02.10."));
        assert!(section.contains("외식직무물품보관"));
        assert!(section.contains("노후화 및 고장"));
        assert!(section.contains("2025.12.16."));
        assert!(section.contains("교육비특별회계"));
        assert!(section.contains("305 (직업준비실1)"));
        assert!(section.contains("폐기"));
        assert!(!section.contains("</hp:tbl>>"));

        // 헤더 높이(3984) + 데이터 행 높이(1줄~3줄 계산값)가 이중 합산(6126)되지 않아야 한다.
        let tbl_start = section.find("<hp:tbl").unwrap();
        let sz_pos = tbl_start + section[tbl_start..].find("<hp:sz").unwrap();
        let tbl_h: i64 = attr_in_tag(start_tag_at(&section, sz_pos), "height")
            .unwrap()
            .parse()
            .unwrap();
        let data_tr_start = section.rfind("<hp:tr><hp:tc").unwrap();
        let data_h = first_cell_height(&section[data_tr_start..]);
        assert_eq!(tbl_h - data_h, 3984, "header height mismatch: {tbl_h} - {data_h}");
        assert_eq!(section.matches("<hp:tr>").count(), 3);
        assert_eq!(section.matches("<hp:tc ").count(), 31);
    }
}
