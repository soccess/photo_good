//! 결과 엑셀(.xlsx) 출력. rust_xlsxwriter 사용.

use crate::db::Db;
use crate::error::{CoreError, CoreResult};
use crate::hwpx::{collect_rows_filtered, HwpxMode};
use rust_xlsxwriter::{Format, Workbook};
use std::path::Path;

pub fn export_result_xlsx_bytes_filtered(
    db: &Db,
    mode: &HwpxMode,
    photo_only: bool,
    workers: Option<&[String]>,
    asset_nos: Option<&[String]>,
) -> CoreResult<(usize, Vec<u8>)> {
    let filtered = collect_rows_filtered(db, mode, photo_only, workers, asset_nos)?;
    let nos: Vec<String> = filtered
        .iter()
        .map(|r| r.asset.asset_manage_no.clone())
        .collect();
    let counts = db.photo_counts_for(&nos)?;
    let workers_map = db.asset_workers_for(&nos)?;

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    let header_fmt = Format::new().set_bold();
    let plain_fmt = Format::new();
    let headers = [
        "물품관리번호",
        "물품목록번호",
        "품명",
        "불용가능여부",
        "내용연수",
        "만료예정일",
        "규격",
        "취득일자",
        "취득금액",
        "수량",
        "단가",
        "실번호",
        "실명",
        "보관장소(대장)",
        "확인장소",
        "운용부서",
        "실사상태",
        "비고",
        "사진수",
        "작업교사",
    ];
    for (c, h) in headers.iter().enumerate() {
        ws.write_string(0, c as u16, *h, &header_fmt)
            .map_err(|e| CoreError::Io(e.to_string()))?;
    }
    let today = chrono::Local::now().date_naive();
    for (i, row) in filtered.iter().enumerate() {
        let r = (i + 1) as u32;
        let a = &row.asset;
        let photo_n = counts.get(&a.asset_manage_no).copied().unwrap_or(0);
        let worker_str = workers_map
            .get(&a.asset_manage_no)
            .map(|v| v.join(", "))
            .unwrap_or_default();
        let chk = a.disposal_check_on(today);
        let disp_loc = a.display_location();
        let disp_act = a.display_actual_location();
        let cells: Vec<crate::export::Cell> = vec![
            Cell::S(&a.asset_manage_no),
            Cell::S(&a.asset_class_no),
            Cell::S(&a.item_name),
            Cell::S(&chk.short_text),
            Cell::S(&a.life_years),
            Cell::S(&chk.expiry_date),
            Cell::S(&a.spec),
            Cell::S(&a.acq_date),
            Cell::N(a.acq_price as f64),
            Cell::N(a.qty as f64),
            Cell::N(a.unit_price as f64),
            Cell::S(&a.room_no),
            Cell::S(&a.room_name),
            Cell::S(&disp_loc),
            Cell::S(&disp_act),
            Cell::S(&a.dept_name),
            Cell::S(&a.status),
            Cell::S(&a.remark),
            Cell::N(photo_n as f64),
            Cell::S(&worker_str),
        ];
        for (c, cell) in cells.iter().enumerate() {
            let res = match cell {
                Cell::S(s) => ws.write_string(r, c as u16, *s, &plain_fmt),
                Cell::N(n) => ws.write_number(r, c as u16, *n, &plain_fmt),
            };
            res.map_err(|e| CoreError::Io(e.to_string()))?;
        }
    }
    let buf = wb
        .save_to_buffer()
        .map_err(|e| CoreError::Io(e.to_string()))?;
    Ok((filtered.len(), buf))
}

pub fn export_result_xlsx_bytes(
    db: &Db,
    mode: &HwpxMode,
    photo_only: bool,
) -> CoreResult<(usize, Vec<u8>)> {
    export_result_xlsx_bytes_filtered(db, mode, photo_only, None, None)
}

pub fn export_result_xlsx(
    db: &Db,
    mode: &HwpxMode,
    photo_only: bool,
    out_path: &Path,
) -> CoreResult<usize> {
    let (count, buf) = export_result_xlsx_bytes(db, mode, photo_only)?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &buf)?;
    Ok(count)
}

enum Cell<'a> {
    S(&'a str),
    N(f64),
}
