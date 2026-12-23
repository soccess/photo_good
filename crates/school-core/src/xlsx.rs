//! `물품등록현황.xlsx` 파싱 + DB upsert 병합 동기화.
//! 구 빌드(`build.mjs`)의 열 매핑 규칙을 그대로 이관했다:
//! - '물품목록번호' 헤더 행 자동 탐색
//! - 합계 행에서 중단, 푸터/빈 행 제외
//! - 물품관리번호 열이 없으면 합성 키 `{목록번호}-{취득일YYYYMMDD}-{순번}` 생성
//!   (실제 학교 엑셀에는 스티커용 취득번호 열이 없고 같은 목록번호가 다수 중복됨)
//! - 기관명은 푸터 셀 '교육청…학교' 패턴에서 자동 추출

use crate::db::Db;
use crate::error::{CoreError, CoreResult};
use crate::model::{parse_room_parts, Asset, SyncReport};
use calamine::{Data, Range, Reader};
use std::collections::HashMap;
use std::path::Path;

type Row = Vec<Data>;

fn cell_str(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.trim().to_string(),
        Data::Bool(b) => b.to_string(),
        Data::Int(n) => n.to_string(),
        Data::Float(f) => {
            if f.fract() == 0.0 {
                format!("{}", *f as i64)
            } else {
                f.to_string()
            }
        }
        Data::DateTime(dt) => {
            let days = dt.as_f64().trunc() as i64;
            if (1..=100_000).contains(&days) {
                chrono::NaiveDate::from_ymd_opt(1899, 12, 30)
                    .and_then(|base| base.checked_add_signed(chrono::Duration::days(days)))
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or_else(|| dt.to_string())
            } else {
                dt.to_string()
            }
        }
        Data::DateTimeIso(s) => s.clone(),
        Data::DurationIso(s) => s.clone(),
        Data::Error(_) => String::new(),
    }
}

fn cell_num(cell: &Data) -> i64 {
    match cell {
        Data::Int(n) => *n,
        Data::Float(f) => f.round() as i64,
        Data::String(s) => {
            let cleaned: String = s
                .chars()
                .filter(|c| c.is_ascii_digit() || *c == '-' || *c == '.')
                .collect();
            if cleaned.is_empty() {
                0
            } else if cleaned.contains('.') {
                cleaned.parse::<f64>().map(|v| v.round() as i64).unwrap_or(0)
            } else {
                cleaned.parse::<i64>().unwrap_or(0)
            }
        }
        _ => 0,
    }
}

/// 다양한 날짜 표기("2024-01-15T00:00:00", "2024.1.5", "20240115")에서 YYYYMMDD 8자리 추출.
fn extract_date_digits(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "00000000".to_string();
    }
    let parts: Vec<&str> = trimmed
        .split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .collect();
    if parts.len() >= 3 && parts[0].len() == 4 {
        if let (Ok(m), Ok(d)) = (parts[1].parse::<u32>(), parts[2].parse::<u32>()) {
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                return format!("{}{m:02}{d:02}", parts[0]);
            }
        }
    }
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 8 {
        digits[..8].to_string()
    } else if digits.is_empty() {
        "00000000".to_string()
    } else {
        format!("{:0>8}", digits)
    }
}

struct ColMap {
    manage: Option<usize>,
    cls: usize,
    name: usize,
    spec: usize,
    date: usize,
    price: usize,
    qty: usize,
    unit: usize,
    loc: usize,
    dept: usize,
    orig: usize,
    life: usize,
}

fn find_col(header: &[String], labels: &[&str]) -> Option<usize> {
    for label in labels {
        if let Some(i) = header.iter().position(|h| h == label) {
            return Some(i);
        }
    }
    for (i, h) in header.iter().enumerate() {
        if labels.iter().any(|l| h.contains(l)) {
            return Some(i);
        }
    }
    None
}

/// 행 배열 -> Asset 목록 변환 (파일 I/O 없는 순수 함수, 테스트 가능).
/// 반환: (자산 목록, 제외 행 수, 기관명 후보)
pub fn rows_to_assets(rows: &[Row]) -> CoreResult<(Vec<Asset>, usize, String)> {
    let header_idx = rows
        .iter()
        .position(|r| r.iter().any(|c| cell_str(c) == "물품목록번호"))
        .ok_or_else(|| CoreError::Excel("헤더 행(물품목록번호)을 찾지 못했습니다.".into()))?;
    let header: Vec<String> = rows[header_idx].iter().map(cell_str).collect();

    let req = |labels: &[&str], what: &str| -> CoreResult<usize> {
        find_col(&header, labels)
            .ok_or_else(|| CoreError::Excel(format!("필수 열을 찾지 못함: {what}")))
    };
    let name_col = find_col(&header, &["물품분류명"])
        .or_else(|| {
            // "물품분류명" 없이 "품명"과 "규격"이 별도로 있는 시트 지원
            if find_col(&header, &["규격"]).is_some() {
                find_col(&header, &["품명"])
            } else {
                None
            }
        })
        .unwrap_or(usize::MAX);
    let spec_col = find_col(&header, &["품명/규격", "규격", "품명"])
        .filter(|&i| i != name_col)
        .or_else(|| find_col(&header, &["품명/규격", "품명", "규격"]))
        .unwrap_or(usize::MAX);
    let col = ColMap {
        manage: find_col(&header, &["물품관리번호", "취득번호", "관리번호"]),
        cls: req(&["물품목록번호"], "물품목록번호")?,
        name: name_col,
        spec: spec_col,
        date: find_col(&header, &["취득일"]).unwrap_or(usize::MAX),
        price: find_col(&header, &["취득금액"]).unwrap_or(usize::MAX),
        qty: find_col(&header, &["수량"]).unwrap_or(usize::MAX),
        unit: find_col(&header, &["단가"]).unwrap_or(usize::MAX),
        loc: req(&["설치장소", "보관장소", "위치"], "보관장소")?,
        dept: find_col(&header, &["운용부서"]).unwrap_or(usize::MAX),
        orig: find_col(&header, &["진행상태"]).unwrap_or(usize::MAX),
        life: find_col(&header, &["내용연수"]).unwrap_or(usize::MAX),
    };

    let get = |r: &Row, idx: usize| -> String {
        if idx == usize::MAX {
            String::new()
        } else {
            r.get(idx).map(cell_str).unwrap_or_default()
        }
    };
    let get_num = |r: &Row, idx: usize| -> i64 {
        if idx == usize::MAX {
            0
        } else {
            r.get(idx).map(cell_num).unwrap_or(0)
        }
    };

    // 기관명: 헤더 이전 상단 행 또는 합계 이후 푸터 행에서 '교육청…학교' 패턴을 우선 탐색
    let find_org_in_row = |r: &Row| -> Option<String> {
        for c in r {
            let s = cell_str(c);
            if s.contains("교육청")
                && (s.contains("학교") || s.contains("미추홀"))
                && s.chars().count() < 40
            {
                return Some(s);
            }
        }
        None
    };
    let mut org = String::new();
    // 푸터(하단) -> 헤더 위 상단 순으로 탐색해 데이터 행(규격 등) 오탐 방지
    for r in rows.iter().rev() {
        let cls = get(r, col.cls);
        let is_data = !cls.is_empty()
            && cls.chars().all(|c| c.is_ascii_digit() || c == '-')
            && cls.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if !is_data {
            if let Some(found) = find_org_in_row(r) {
                org = found;
                break;
            }
        }
    }
    if org.is_empty() {
        for r in rows {
            if let Some(found) = find_org_in_row(r) {
                org = found;
                break;
            }
        }
    }

    let mut assets = Vec::new();
    let mut excluded = 0usize;
    let mut group_seq: HashMap<String, usize> = HashMap::new();
    for r in &rows[header_idx + 1..] {
        let cls = get(r, col.cls);
        if cls.is_empty() {
            excluded += 1;
            continue;
        }
        if cls.starts_with("합계") || cls.chars().filter(|c| !c.is_whitespace()).collect::<String>() == "합계" {
            break; // 합계 행에서 중단 (구 규칙과 동일)
        }
        let cls_digits_ok = cls
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-')
            && cls.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if !cls_digits_ok {
            excluded += 1;
            continue; // 푸터 등
        }
        let date = get(r, col.date);
        let date_digits = extract_date_digits(&date);
        let spec = get(r, col.spec);
        let mut name = get(r, col.name);
        if name.is_empty() {
            name = spec.split(',').next().unwrap_or("").trim().to_string();
        }
        let manage_no = match col.manage {
            Some(mi) => {
                let v = get(r, mi);
                if v.is_empty() {
                    // 합성 키
                    let key = format!("{cls}|{date_digits}");
                    let seq = group_seq.entry(key).or_insert(0);
                    *seq += 1;
                    format!("{cls}-{date_digits}-{seq}")
                } else {
                    v
                }
            }
            None => {
                let key = format!("{cls}|{date_digits}");
                let seq = group_seq.entry(key).or_insert(0);
                *seq += 1;
                format!("{cls}-{date_digits}-{seq}")
            }
        };
        let qty_raw = get_num(r, col.qty);
        let loc_raw = get(r, col.loc);
        let (room_no, room_name) = parse_room_parts(&loc_raw);
        assets.push(Asset {
            asset_manage_no: manage_no,
            asset_class_no: cls,
            item_name: name,
            spec,
            acq_date: date,
            acq_price: get_num(r, col.price),
            qty: if qty_raw == 0 { 1 } else { qty_raw },
            unit_price: get_num(r, col.unit),
            location: loc_raw,
            room_no,
            room_name,
            dept_name: get(r, col.dept),
            orig_status: get(r, col.orig),
            life_years: get(r, col.life),
            ..Default::default()
        });
    }
    Ok((assets, excluded, org))
}

/// xlsx 파일 -> 시트 행 (첫 번째 시트)
pub fn read_xlsx_rows(path: &Path) -> CoreResult<Vec<Row>> {
    let mut wb = calamine::open_workbook_auto(path)
        .map_err(|e| CoreError::Excel(format!("엑셀 열기 실패 {}: {e}", path.display())))?;
    let sheet_name = wb
        .sheet_names()
        .first()
        .cloned()
        .ok_or_else(|| CoreError::Excel("시트가 없습니다.".into()))?;
    let range: Range<Data> = wb
        .worksheet_range(&sheet_name)
        .map_err(|e| CoreError::Excel(format!("시트 읽기 실패: {e}")))?;
    Ok(range.rows().map(|r| r.to_vec()).collect())
}

/// 합성 관리번호(`{목록번호}-{취득일YYYYMMDD}-{순번}`) 재동기화 시
/// 엑셀 행 순서가 바뀌거나 중간 행이 추가/삭제돼도 기존 DB의 사진·실사 상태가
/// 다른 물품으로 밀리지 않도록 `(목록번호, 취득일, 설치장소, 규격, 취득금액)` 지문으로 기존 키를 보존한다.
fn reconcile_synthetic_keys(db: &Db, assets: &mut [Asset]) -> CoreResult<()> {
    let existing = db.all_assets()?;
    if existing.is_empty() {
        return Ok(());
    }
    type GroupKey = (String, String);
    type Fingerprint = (String, String, i64);

    // 그룹별 기존 합성 키 최대 순번 추적
    let mut max_seq: HashMap<GroupKey, usize> = HashMap::new();
    // 그룹 -> 지문 -> 사용 가능한 기존 asset_manage_no 목록
    let mut pool: HashMap<GroupKey, HashMap<Fingerprint, Vec<String>>> = HashMap::new();

    for e in &existing {
        let dd = extract_date_digits(&e.acq_date);
        let prefix = format!("{}-{dd}-", e.asset_class_no);
        if let Some(tail) = e.asset_manage_no.strip_prefix(&prefix) {
            if let Ok(seq) = tail.parse::<usize>() {
                let gk = (e.asset_class_no.clone(), dd);
                let entry = max_seq.entry(gk.clone()).or_insert(0);
                if seq > *entry {
                    *entry = seq;
                }
                let fp = (e.location.clone(), e.spec.clone(), e.acq_price);
                pool.entry(gk)
                    .or_default()
                    .entry(fp)
                    .or_default()
                    .push(e.asset_manage_no.clone());
            }
        }
    }

    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut unmatched_indices: Vec<usize> = Vec::new();

    // 1차: 지문(장소·규격·금액) 완전 일치하는 기존 합성 키 재사용
    for (idx, a) in assets.iter_mut().enumerate() {
        let dd = extract_date_digits(&a.acq_date);
        let prefix = format!("{}-{dd}-", a.asset_class_no);
        if !a.asset_manage_no.starts_with(&prefix) {
            // 엑셀에 명시된 관리번호가 있는 경우 건드리지 않음
            used.insert(a.asset_manage_no.clone());
            continue;
        }
        let gk = (a.asset_class_no.clone(), dd);
        let fp = (a.location.clone(), a.spec.clone(), a.acq_price);
        if let Some(list) = pool.get_mut(&gk).and_then(|m| m.get_mut(&fp)) {
            if let Some(pos) = list.iter().position(|id| !used.contains(id)) {
                let reused = list.remove(pos);
                used.insert(reused.clone());
                a.asset_manage_no = reused;
                continue;
            }
        }
        unmatched_indices.push(idx);
    }

    // 2차: 신규 또는 속성이 바뀐 항목은 기존 최대 순번 다음 번호 부여 (충돌 방지)
    for idx in unmatched_indices {
        let a = &mut assets[idx];
        if !used.contains(&a.asset_manage_no)
            && !existing.iter().any(|e| e.asset_manage_no == a.asset_manage_no)
        {
            used.insert(a.asset_manage_no.clone());
            continue;
        }
        let dd = extract_date_digits(&a.acq_date);
        let gk = (a.asset_class_no.clone(), dd.clone());
        let seq = max_seq.entry(gk).or_insert(0);
        loop {
            *seq += 1;
            let cand = format!("{}-{dd}-{}", a.asset_class_no, *seq);
            if !used.contains(&cand) {
                used.insert(cand.clone());
                a.asset_manage_no = cand;
                break;
            }
        }
    }
    Ok(())
}

/// 엑셀 파일을 DB에 병합 동기화한다 (plan.md §2.2 Upsert 정책).
pub fn sync_xlsx(db: &Db, path: &Path) -> CoreResult<SyncReport> {
    let rows = read_xlsx_rows(path)?;
    let (mut assets, excluded, org) = rows_to_assets(&rows)?;
    if assets.is_empty() {
        return Err(CoreError::Excel("데이터 행이 0건입니다.".into()));
    }
    reconcile_synthetic_keys(db, &mut assets)?;
    let (inserted, updated) = db.upsert_assets(&assets)?;
    let source = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    db.log_sync(&source, inserted, updated, excluded)?;
    if !org.is_empty() && db.meta_get("기관명")?.is_empty() {
        db.meta_set("기관명", &org)?;
    }
    Ok(SyncReport {
        source_file: source,
        inserted,
        updated,
        excluded,
        total_rows: assets.len(),
        org,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Data {
        Data::String(v.to_string())
    }

    #[test]
    fn synthetic_manage_no_and_footer_stop() {
        let rows = vec![
            vec![s("제목 행")],
            vec![
                s("물품목록번호"),
                s("물품분류명"),
                s("품명/규격"),
                s("취득일"),
                s("취득금액"),
                s("수량"),
                s("단가"),
                s("설치장소"),
                s("운용부서"),
                s("진행상태"),
                s("내용연수"),
            ],
            vec![
                s("1042"),
                s("예취기"),
                s("예취기 HS-500"),
                s("2024-01-15"),
                Data::Int(120000),
                Data::Int(2),
                Data::Int(60000),
                s("312 전공2-1"),
                s("행정실"),
                s("보유"),
                s("7"),
            ],
            vec![
                s("1042"),
                s("예취기"),
                s("예취기 HS-500"),
                s("2024-01-15"),
                Data::Int(120000),
                Data::Int(1),
                Data::Int(120000),
                s("312 전공2-1"),
                s("행정실"),
                s("보유"),
                s("7"),
            ],
            vec![s("합계"), s(""), s(""), s(""), Data::Int(240000)],
        ];
        let (assets, _, _) = rows_to_assets(&rows).unwrap();
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].asset_manage_no, "1042-20240115-1");
        assert_eq!(assets[1].asset_manage_no, "1042-20240115-2");
        assert_eq!(assets[0].acq_price, 120000);
        assert_eq!(assets[0].qty, 2);

        // 공백 포함 '합 계' 행에서도 정상 중단되어야 한다
        let mut rows_spaced = rows.clone();
        rows_spaced[4][0] = s("합 계");
        rows_spaced.push(vec![
            s("9999"),
            s("합계뒤행"),
            s("규격"),
            s("2024-01-15"),
            Data::Int(100),
            Data::Int(1),
            Data::Int(100),
            s("장소"),
            s("행정실"),
            s("보유"),
            s("5"),
        ]);
        let (assets2, _, _) = rows_to_assets(&rows_spaced).unwrap();
        assert_eq!(assets2.len(), 2);
    }

    #[test]
    fn date_iso_and_decimal_price_parsing() {
        assert_eq!(extract_date_digits("2024-01-15T00:00:00"), "20240115");
        assert_eq!(extract_date_digits("2024.1.5"), "20240105");
        assert_eq!(extract_date_digits("20240115"), "20240115");
        assert_eq!(cell_num(&Data::String("120,000.00".into())), 120000);
        assert_eq!(cell_num(&Data::String("1200.50".into())), 1201);
        assert_eq!(cell_num(&Data::Float(999.6)), 1000);
    }
}
