//! 앱1: 대량 사진 AI 자동 매칭기 (단독 실행 Slint).
//! 1탭 DB/엑셀 · 2탭 AI 일괄분석 · 3탭 검수/수동보정 · 4탭 통계/HWPX/엑셀
//! Windows UIA 스크린리더(NVDA·내레이터) 접근성 지원 (StandardListView + 읽기전용 포커스 가능 필드).

use school_core::batch::{self, ReviewItem};
use school_core::db::Db;
use school_core::hwpx::{HwpxMeta, HwpxMode};
use school_core::image_proc::process_image_file;
use school_core::model::{DisposalEligibility, SearchFilter, STATUS_UNCHECKED};
use school_core::xlsx;
use slint::{ComponentHandle, ModelRc, StandardListViewItem, Timer, TimerMode, VecModel};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

const PAGE_SIZE: usize = 100;

#[derive(Default)]
struct Shared {
    db: Option<Db>,
    review: Vec<ReviewItem>,
    asset_nos: Vec<String>,
    page_offset: usize,
    manual_nos: Vec<String>,
    manual_selected: Option<String>,
    selected_no: Option<String>,
    logs: Vec<String>,
}

struct BatchProgress {
    current: String,
    ratio: f32,
    counts: String,
    done: bool,
    review: Vec<ReviewItem>,
    error: Option<String>,
}

fn lock_shared(m: &Arc<Mutex<Shared>>) -> std::sync::MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn log(ui: &MainWindow, sh: &mut Shared, msg: &str) {
    let stamp = chrono_stamp();
    sh.logs.push(format!("[{stamp}] {msg}"));
    if sh.logs.len() > 150 {
        let excess = sh.logs.len() - 150;
        sh.logs.drain(0..excess);
    }
    let model: Vec<StandardListViewItem> = sh
        .logs
        .iter()
        .rev()
        .map(|s| StandardListViewItem::from(s.as_str()))
        .collect();
    ui.set_logs(ModelRc::new(VecModel::from(model)));
}

fn chrono_stamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn refresh_summary(ui: &MainWindow, sh: &Shared) {
    let Some(db) = &sh.db else {
        ui.set_summary("DB를 열면 현황이 표시됩니다.".into());
        return;
    };
    match db.stats() {
        Ok(s) => {
            let g = |k: &str| s.by_status.get(k).copied().unwrap_or(0);
            let done = s.total.saturating_sub(g(STATUS_UNCHECKED));
            let pct = if s.total > 0 { done * 100 / s.total } else { 0 };
            ui.set_summary(
                format!(
                    "전체 {}건 · ★불용가능(연수경과) {}건 · 불용불가 {}건 · 연수미지정 {}건 | 실사완료 {}건({}%) · 사진 {}장 | 미확인 {} · 운용중 {} · 불용대상 {} · 위치변경 {}",
                    s.total,
                    s.eligible_disposal,
                    s.not_yet_disposal,
                    s.unknown_disposal,
                    done,
                    pct,
                    s.photos,
                    g("미확인"),
                    g("운용중"),
                    g("불용대상"),
                    g("위치변경")
                )
                .into(),
            );
        }
        Err(e) => ui.set_summary(format!("현황 조회 실패: {e}").into()),
    }
    // DB app_meta에 저장된 학교명/조서 설정 자동 불러오기 (비어 있을 때만 채워 사용자 편집 보호)
    if ui.get_org_name().is_empty() {
        ui.set_org_name(db.meta_get("기관명").unwrap_or_default().into());
    }
    if ui.get_dept_name().is_empty() {
        ui.set_dept_name(db.meta_get("hwpx_dept").unwrap_or_default().into());
    }
    if ui.get_doc_title().is_empty() {
        ui.set_doc_title(db.meta_get("hwpx_title").unwrap_or_default().into());
    }
    if ui.get_usage_name().is_empty() {
        ui.set_usage_name(db.meta_get("hwpx_usage").unwrap_or_default().into());
    }
    if ui.get_account_name().is_empty() {
        ui.set_account_name(db.meta_get("hwpx_account").unwrap_or_default().into());
    }
    if ui.get_opinion_name().is_empty() {
        ui.set_opinion_name(db.meta_get("hwpx_opinion").unwrap_or_default().into());
    }
    let saved_unit = db.meta_get("hwpx_unit").unwrap_or_default();
    if !saved_unit.is_empty() && (ui.get_unit_name().is_empty() || ui.get_unit_name().as_str() == "개") {
        ui.set_unit_name(saved_unit.into());
    }
}

fn format_asset_list_item(
    a: &school_core::model::Asset,
    photo_n: i64,
    prefix: Option<&str>,
    today: chrono::NaiveDate,
) -> StandardListViewItem {
    let base_name = if a.item_name.is_empty() {
        "(품명 없음)"
    } else {
        a.item_name.as_str()
    };
    let dc = a.disposal_check_on(today);
    let elig_tag = match dc.status {
        DisposalEligibility::Eligible => format!("★{}", dc.short_text),
        DisposalEligibility::NotYet => format!("✕{}", dc.short_text),
        DisposalEligibility::Unknown => dc.short_text,
    };
    let loc = if !a.actual_location.is_empty() {
        a.actual_location.as_str()
    } else if !a.location.is_empty() {
        a.location.as_str()
    } else {
        "-"
    };
    // 품명과 불용가능 여부를 가장 앞쪽에 배치해 시각/스크린리더 모두 최우선으로 인식하게 한다.
    let head = match prefix {
        Some(p) => format!("{base_name} | {elig_tag} | [{p}] [{st}]", st = a.status),
        None => format!("{base_name} | {elig_tag} | [{st}]", st = a.status),
    };
    let text = format!(
        "{head} — {} · {} · 취득 {} · 사진 {}장{}",
        a.asset_manage_no,
        loc,
        if a.acq_date.is_empty() { "-" } else { a.acq_date.as_str() },
        photo_n,
        if a.remark.is_empty() {
            String::new()
        } else {
            format!(" · 사유: {}", a.remark)
        }
    );
    StandardListViewItem::from(text.as_str())
}

fn update_selected_detail(ui: &MainWindow, db: &Db, no: &str) {
    match db.get_asset(no) {
        Ok(Some(a)) => {
            let photos = db.list_photo_metas(no).map(|v| v.len()).unwrap_or(0);
            let dc = a.disposal_check();
            let elig_code = match dc.status {
                DisposalEligibility::Eligible => 1,
                DisposalEligibility::NotYet => 2,
                DisposalEligibility::Unknown => 0,
            };
            ui.set_selected_elig_code(elig_code);
            ui.set_selected_eligibility(
                format!(
                    "{} — {}",
                    if a.item_name.is_empty() { "(품명 없음)" } else { &a.item_name },
                    dc.detail_text
                )
                .into(),
            );
            let loc = if a.actual_location.is_empty() {
                &a.location
            } else {
                &a.actual_location
            };
            let life_txt = if a.life_years.is_empty() {
                "미지정".to_string()
            } else {
                format!("{}년", a.life_years)
            };
            let workers = db.asset_workers(no).unwrap_or_default();
            let worker_txt = if workers.is_empty() {
                "-".to_string()
            } else {
                workers.join(", ")
            };
            ui.set_selected_detail(
                format!(
                    "{} | {} | 내용연수 {} | 취득 {} | 목록 {} | 규격 {} | 장소 {} | 부서 {} | {}원 | 상태 {} | 작업교사 {} | 사진 {}장",
                    a.item_name,
                    dc.label,
                    life_txt,
                    if a.acq_date.is_empty() { "-" } else { &a.acq_date },
                    a.asset_class_no,
                    if a.spec.is_empty() { "-" } else { &a.spec },
                    if loc.is_empty() { "-" } else { loc },
                    if a.dept_name.is_empty() { "-" } else { &a.dept_name },
                    a.acq_price,
                    a.status,
                    worker_txt,
                    photos
                )
                .into(),
            );
            ui.set_edit_actual_loc(a.actual_location.into());
            ui.set_edit_remark(a.remark.into());
        }
        _ => {
            ui.set_selected_elig_code(0);
            ui.set_selected_eligibility("물품을 찾을 수 없습니다.".into());
            ui.set_selected_detail("물품을 찾을 수 없습니다.".into());
            ui.set_edit_actual_loc("".into());
            ui.set_edit_remark("".into());
        }
    }
}

fn clear_selection_state(ui: &MainWindow, sh: &mut Shared) {
    sh.selected_no = None;
    sh.manual_selected = None;
    sh.asset_nos.clear();
    sh.manual_nos.clear();
    sh.review.clear();
    sh.page_offset = 0;
    ui.set_selected_asset_index(-1);
    ui.set_selected_elig_code(0);
    ui.set_selected_eligibility("목록에서 물품을 선택하면 보유기간(내용연수) 기준 불용 가능 여부가 표시됩니다.".into());
    ui.set_selected_detail("목록에서 물품을 선택하면 상세 정보가 표시됩니다.".into());
    ui.set_edit_actual_loc("".into());
    ui.set_edit_remark("".into());
    ui.set_selected_review(-1);
    ui.set_review_detail("검수 목록에서 항목을 선택하면 판독 내용과 추천 후보가 표시됩니다.".into());
    ui.set_has_review_preview(false);
    clear_review_cands(ui);
    ui.set_review_items(ModelRc::new(VecModel::from(Vec::<StandardListViewItem>::new())));
    ui.set_selected_manual_index(-1);
    ui.set_manual_selected_text("수동 연결할 물품을 검색해 선택하세요.".into());
    ui.set_manual_results(ModelRc::new(VecModel::from(Vec::<StandardListViewItem>::new())));
}

fn clear_review_cands(ui: &MainWindow) {
    ui.set_rev_cand1("".into());
    ui.set_rev_cand2("".into());
    ui.set_rev_cand3("".into());
    ui.set_rev_cand4("".into());
    ui.set_rev_cand5("".into());
}

fn open_db_at(ui: &MainWindow, sh: &mut Shared, path: &Path) {
    clear_selection_state(ui, sh);
    // DB 전환 시 이전 학교/DB의 HWPX 메타가 새 DB에 오염되지 않도록 초기화
    ui.set_org_name("".into());
    ui.set_dept_name("".into());
    ui.set_doc_title("".into());
    ui.set_usage_name("".into());
    ui.set_account_name("".into());
    ui.set_opinion_name("".into());
    ui.set_unit_name("개".into());
    match Db::open(path) {
        Ok(db) => {
            let total = db.stats().map(|s| s.total).unwrap_or(0);
            sh.db = Some(db);
            ui.set_db_path(path.to_string_lossy().to_string().into());
            log(
                ui,
                sh,
                &format!("DB 열기 완료: {} ({}건)", path.display(), total),
            );
        }
        Err(e) => {
            sh.db = None;
            log(ui, sh, &format!("DB 열기 실패: {e}"));
        }
    }
    refresh_summary(ui, sh);
    refresh_assets(ui, sh);
    refresh_location_stats(ui, sh);
}

fn refresh_assets(ui: &MainWindow, sh: &mut Shared) {
    let status_val = ui.get_status_filter().to_string();
    let status = if status_val == "전체" {
        String::new()
    } else {
        status_val
    };
    let eligibility = match ui.get_elig_filter().as_str() {
        "불용가능만" => "eligible".to_string(),
        "불용불가만" => "not_yet".to_string(),
        "연수미지정" => "unknown".to_string(),
        _ => String::new(),
    };
    let filter = SearchFilter {
        query: ui.get_asset_query().to_string(),
        status,
        location: String::new(),
        eligibility,
        worker: String::new(),
        limit: PAGE_SIZE,
        offset: sh.page_offset,
    };
    let search_res = match &sh.db {
        Some(db) => db.search(&filter),
        None => {
            ui.set_assets(ModelRc::new(VecModel::from(Vec::<StandardListViewItem>::new())));
            ui.set_page_info("열린 DB가 없습니다. 위에서 DB 파일을 선택하거나 엑셀을 동기화하세요.".into());
            ui.set_has_prev_page(false);
            ui.set_has_next_page(false);
            return;
        }
    };
    match search_res {
        Ok(r) => {
            let today = chrono::Local::now().date_naive();
            let mut nos: Vec<String> = r.rows.iter().map(|a| a.asset_manage_no.clone()).collect();
            let mut rows: Vec<StandardListViewItem> = r
                .rows
                .iter()
                .map(|a| {
                    format_asset_list_item(
                        a,
                        r.photo_counts.get(&a.asset_manage_no).copied().unwrap_or(0),
                        None,
                        today,
                    )
                })
                .collect();
            let rel_n = r.related_rows.len();
            for rel in &r.related_rows {
                nos.push(rel.asset.asset_manage_no.clone());
                rows.push(format_asset_list_item(
                    &rel.asset,
                    r.photo_counts
                        .get(&rel.asset.asset_manage_no)
                        .copied()
                        .unwrap_or(0),
                    Some(&rel.reason),
                    today,
                ));
            }
            let prev_selected = sh.selected_no.clone();
            let restored_idx = prev_selected
                .as_ref()
                .and_then(|no| nos.iter().position(|x| x == no))
                .map(|i| i as i32)
                .unwrap_or(-1);
            sh.asset_nos = nos;
            if restored_idx < 0 {
                sh.selected_no = None;
                ui.set_selected_elig_code(0);
                ui.set_selected_eligibility(
                    "목록에서 물품을 선택하면 보유기간(내용연수) 기준 불용 가능 여부가 표시됩니다."
                        .into(),
                );
                ui.set_selected_detail("목록에서 물품을 선택하면 상세 정보가 표시됩니다.".into());
                ui.set_edit_actual_loc("".into());
                ui.set_edit_remark("".into());
            }
            if r.total > 0 && r.rows.is_empty() && sh.page_offset > 0 {
                sh.page_offset = ((r.total - 1) / PAGE_SIZE) * PAGE_SIZE;
                refresh_assets(ui, sh);
                return;
            }
            let start = if r.total == 0 { 0 } else { sh.page_offset + 1 };
            let end = (sh.page_offset + r.rows.len()).min(r.total);
            let page_txt = if rel_n > 0 {
                format!(
                    "총 {}건 중 {}~{}번 표시 (+ 의미유사 {}건)",
                    r.total, start, end, rel_n
                )
            } else {
                format!("총 {}건 중 {}~{}번 표시", r.total, start, end)
            };
            ui.set_page_info(page_txt.clone().into());
            ui.set_has_prev_page(sh.page_offset > 0);
            ui.set_has_next_page(sh.page_offset + r.rows.len() < r.total);
            ui.set_assets(ModelRc::new(VecModel::from(rows)));
            ui.set_selected_asset_index(restored_idx);
            log(ui, sh, &format!("목록 갱신: {page_txt}"));
        }
        Err(e) => log(ui, sh, &format!("검색 실패: {e}")),
    }
}

fn refresh_review(ui: &MainWindow, sh: &Shared) {
    let rows: Vec<StandardListViewItem> = sh
        .review
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let top = it
                .candidates
                .first()
                .map(|(_, nm, sc)| format!(" · 1순위: {nm} {:.0}%", sc * 100.0))
                .unwrap_or_default();
            let s = format!(
                "{}. {} — {} (동반 {}장{})",
                i + 1,
                it.file_name,
                it.reason,
                it.companion_files.len(),
                top
            );
            StandardListViewItem::from(s.as_str())
        })
        .collect();
    ui.set_review_items(ModelRc::new(VecModel::from(rows)));
    if sh.review.is_empty() {
        ui.set_selected_review(-1);
        ui.set_review_detail("검수 대기 항목이 없습니다.".into());
        ui.set_has_review_preview(false);
        clear_review_cands(ui);
    }
}

fn load_review_selection(ui: &MainWindow, sh: &Shared, idx: i32) {
    if idx < 0 || (idx as usize) >= sh.review.len() {
        ui.set_review_detail("검수 목록에서 항목을 선택하면 판독 내용과 추천 후보가 표시됩니다.".into());
        ui.set_has_review_preview(false);
        clear_review_cands(ui);
        return;
    }
    let it = &sh.review[idx as usize];
    let text_preview = if it.recognized_text.is_empty() {
        "없음".to_string()
    } else {
        it.recognized_text.replace('\n', " / ").chars().take(100).collect()
    };
    ui.set_review_detail(
        format!(
            "파일: {} (동반 {}장) | 사유: {} | 판독: {}",
            it.file_name,
            it.companion_files.len(),
            it.reason,
            text_preview
        )
        .into(),
    );
    let mut cand = [String::new(), String::new(), String::new(), String::new(), String::new()];
    for (i, (no, name, score)) in it.candidates.iter().take(5).enumerate() {
        cand[i] = format!("{name} ({no}) {:.0}%", score * 100.0);
    }
    ui.set_rev_cand1(cand[0].clone().into());
    ui.set_rev_cand2(cand[1].clone().into());
    ui.set_rev_cand3(cand[2].clone().into());
    ui.set_rev_cand4(cand[3].clone().into());
    ui.set_rev_cand5(cand[4].clone().into());

    // 선택된 검수 사진 미리보기 로드
    match slint::Image::load_from_path(&it.sticker_file) {
        Ok(img) => {
            ui.set_review_preview(img);
            ui.set_has_review_preview(true);
        }
        Err(_) => {
            ui.set_has_review_preview(false);
        }
    }
}

fn refresh_location_stats(ui: &MainWindow, sh: &Shared) {
    let Some(db) = &sh.db else {
        ui.set_location_stats("DB를 먼저 여세요.".into());
        return;
    };
    match db.location_stats() {
        Ok(rows) => {
            let mut s = String::from("보관장소별 실사 현황 (장소 · 전체 · 완료):\n");
            for (loc, total, done) in rows {
                s.push_str(&format!(
                    "  {} · {total}건 · 완료 {done}건{}\n",
                    if loc.is_empty() { "(미등록)" } else { &loc },
                    if total > 0 {
                        format!(" ({:.0}%)", done as f64 * 100.0 / total as f64)
                    } else {
                        String::new()
                    }
                ));
            }
            ui.set_location_stats(s.into());
        }
        Err(e) => ui.set_location_stats(format!("통계 조회 실패: {e}").into()),
    }
}

fn pick_file(title: &str, filter_name: &str, exts: &[&str]) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter(filter_name, exts)
        .pick_file()
}

fn hwpx_mode(ui: &MainWindow) -> HwpxMode {
    match ui.get_filter_mode().as_str() {
        "불용대상만" => HwpxMode::Disposal,
        "전체 실사완료분" => HwpxMode::Done,
        "미확인만" => HwpxMode::Unchecked,
        "특정 교실" => HwpxMode::Location(ui.get_filter_loc().to_string()),
        _ => HwpxMode::All,
    }
}

fn find_default_db() -> Option<PathBuf> {
    let cwd = PathBuf::from("school_assets.db");
    if cwd.exists() {
        return Some(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let next = dir.join("school_assets.db");
            if next.exists() {
                return Some(next);
            }
            // target/release 또는 target/debug 에서 실행 시 프로젝트 루트 확인
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let candidate = root.join("school_assets.db");
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn main() {
    let ui = MainWindow::new().unwrap();
    let shared = Arc::new(Mutex::new(Shared::default()));
    let batch_prog = Arc::new(Mutex::new(BatchProgress {
        current: String::new(),
        ratio: 0.0,
        counts: String::new(),
        done: false,
        review: Vec::new(),
        error: None,
    }));

    ui.set_template_path(
        find_default_template()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_out_folder(".".into());
    ui.set_engine_note(default_engine_note().into());
    ui.set_survey_date(chrono_today().into());

    // 초기 DB 자동 탐색 및 열기 (CWD > exe 옆 > 프로젝트 루트)
    {
        let mut sh = lock_shared(&shared);
        if let Some(default_db) = find_default_db() {
            open_db_at(&ui, &mut sh, &default_db);
        } else {
            refresh_summary(&ui, &sh);
            refresh_assets(&ui, &mut sh);
        }
    }

    // ---------- 1탭 콜백 ----------
    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_browse_db(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = pick_file("DB 파일 선택", "SQLite DB", &["db"]) {
            let mut shg = lock_shared(&sh);
            open_db_at(&ui, &mut shg, &p);
        }
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_open_db(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let path = PathBuf::from(ui.get_db_path().to_string());
        let mut shg = lock_shared(&sh);
        open_db_at(&ui, &mut shg, &path);
    });

    let ui_w = ui.as_weak();
    ui.on_browse_xlsx(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = pick_file("물품보유현황.xlsx 선택", "Excel", &["xlsx", "xls"]) {
            ui.set_xlsx_path(p.to_string_lossy().to_string().into());
        }
    });

    // 엑셀 병합 동기화 (백그라운드 스레드 실행으로 UI 프리징 방지)
    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_sync_xlsx(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        let path_str = ui.get_xlsx_path().to_string();
        let db_path = {
            let mut shg = lock_shared(&sh);
            if path_str.trim().is_empty() {
                log(&ui, &mut shg, "엑셀 파일을 먼저 선택하세요.");
                return;
            }
            match &shg.db {
                Some(db) => db.path.clone(),
                None => {
                    // DB가 아직 열려 있지 않으면 현재 db_path로 자동 생성/오픈
                    let p = PathBuf::from(ui.get_db_path().to_string());
                    open_db_at(&ui, &mut shg, &p);
                    match &shg.db {
                        Some(db) => db.path.clone(),
                        None => return,
                    }
                }
            }
        };
        ui.set_busy(true);
        let sh_bg = sh.clone();
        let ui_bg = ui.as_weak();
        std::thread::spawn(move || {
            let res = (|| -> Result<school_core::model::SyncReport, String> {
                let db = Db::open(&db_path).map_err(|e| e.to_string())?;
                xlsx::sync_xlsx(&db, Path::new(&path_str)).map_err(|e| e.to_string())
            })();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_bg.upgrade() {
                    ui.set_busy(false);
                    let mut shg = lock_shared(&sh_bg);
                    match res {
                        Ok(rep) => {
                            shg.page_offset = 0;
                            log(
                                &ui,
                                &mut shg,
                                &format!(
                                    "엑셀 병합 완료: 신규 {} / 갱신 {} / 제외 {} (기관: {})",
                                    rep.inserted, rep.updated, rep.excluded, rep.org
                                ),
                            );
                        }
                        Err(e) => log(&ui, &mut shg, &format!("엑셀 동기화 실패: {e}")),
                    }
                    refresh_summary(&ui, &shg);
                    refresh_assets(&ui, &mut shg);
                    refresh_location_stats(&ui, &shg);
                }
            });
        });
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_search_assets(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        shg.page_offset = 0;
        refresh_assets(&ui, &mut shg);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_prev_page(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        shg.page_offset = shg.page_offset.saturating_sub(PAGE_SIZE);
        refresh_assets(&ui, &mut shg);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_next_page(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        shg.page_offset = shg.page_offset.saturating_add(PAGE_SIZE);
        refresh_assets(&ui, &mut shg);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_select_asset(move |idx: i32| {
        let Some(ui) = ui_w.upgrade() else { return };
        if idx < 0 {
            return;
        }
        let mut shg = lock_shared(&sh);
        let no = match shg.asset_nos.get(idx as usize) {
            Some(n) => n.clone(),
            None => return,
        };
        shg.selected_no = Some(no.clone());
        if let Some(db) = &shg.db {
            update_selected_detail(&ui, db, &no);
        }
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_set_status(move |new_status: slint::SharedString| {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let Some(no) = shg.selected_no.clone() else {
            log(&ui, &mut shg, "먼저 목록에서 물품을 선택하세요.");
            return;
        };
        let st = new_status.to_string();
        let res = shg
            .db
            .as_ref()
            .map(|db| db.update_asset_fields(&no, Some(&st), None, None));
        match res {
            Some(Ok(_)) => log(&ui, &mut shg, &format!("상태 변경: {no} → {st}")),
            Some(Err(e)) => log(&ui, &mut shg, &format!("상태 변경 실패: {e}")),
            None => log(&ui, &mut shg, "열린 DB가 없습니다."),
        }
        if let Some(db) = &shg.db {
            update_selected_detail(&ui, db, &no);
        }
        refresh_summary(&ui, &shg);
        refresh_assets(&ui, &mut shg);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_save_asset_fields(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let Some(no) = shg.selected_no.clone() else {
            log(&ui, &mut shg, "먼저 목록에서 물품을 선택하세요.");
            return;
        };
        let actual = ui.get_edit_actual_loc().to_string();
        let remark = ui.get_edit_remark().to_string();
        let res = shg
            .db
            .as_ref()
            .map(|db| db.update_asset_fields(&no, None, Some(&actual), Some(&remark)));
        match res {
            Some(Ok(_)) => log(&ui, &mut shg, &format!("장소·불용사유 저장: {no}")),
            Some(Err(e)) => log(&ui, &mut shg, &format!("저장 실패: {e}")),
            None => log(&ui, &mut shg, "열린 DB가 없습니다."),
        }
        if let Some(db) = &shg.db {
            update_selected_detail(&ui, db, &no);
        }
        refresh_assets(&ui, &mut shg);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_attach_photo(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let no = {
            let mut shg = lock_shared(&sh);
            match shg.selected_no.clone() {
                Some(no) => no,
                None => {
                    log(&ui, &mut shg, "먼저 목록에서 물품을 선택하세요.");
                    return;
                }
            }
        };
        let Some(files) = rfd::FileDialog::new()
            .set_title("첨부 사진 선택")
            .add_filter("이미지", &["jpg", "jpeg", "png", "webp", "bmp"])
            .pick_files()
        else {
            return;
        };
        let mut shg = lock_shared(&sh);
        let mut ok = 0usize;
        let mut errs: Vec<String> = Vec::new();
        if let Some(db) = &shg.db {
            for f in &files {
                match process_image_file(f) {
                    Ok(p) => match db.add_processed_photo(&no, "물품전체", &p, "", "수동첨부", None) {
                        Ok(_) => ok += 1,
                        Err(e) => errs.push(format!("{}: {e}", f.display())),
                    },
                    Err(e) => errs.push(format!("{}: {e}", f.display())),
                }
            }
            update_selected_detail(&ui, db, &no);
        }
        for e in &errs {
            log(&ui, &mut shg, &format!("사진 첨부 실패: {e}"));
        }
        log(
            &ui,
            &mut shg,
            &format!("사진 {ok}장을 {no}에 첨부했습니다 (실패 {}건).", errs.len()),
        );
        refresh_summary(&ui, &shg);
        refresh_assets(&ui, &mut shg);
    });

    // ---------- 2탭 콜백 (AI 일괄 분석) ----------
    let ui_w = ui.as_weak();
    ui.on_browse_folder(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = rfd::FileDialog::new().set_title("사진 폴더 선택").pick_folder() {
            ui.set_photo_folder(p.to_string_lossy().to_string().into());
        }
    });

    let sh = shared.clone();
    let bp = batch_prog.clone();
    let ui_w = ui.as_weak();
    ui.on_start_batch(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_batch_running() {
            return;
        }
        let folder = ui.get_photo_folder().to_string();
        let db_path = {
            let mut shg = lock_shared(&sh);
            if folder.trim().is_empty() {
                log(&ui, &mut shg, "사진 폴더를 먼저 지정하세요.");
                return;
            }
            let p = match &shg.db {
                Some(db) => db.path.clone(),
                None => {
                    log(&ui, &mut shg, "열린 DB가 없습니다. 1탭에서 DB를 먼저 여세요.");
                    return;
                }
            };
            log(&ui, &mut shg, &format!("AI 일괄 분석 시작: {folder}"));
            p
        };
        {
            let mut p = bp.lock().unwrap_or_else(|e| e.into_inner());
            *p = BatchProgress {
                current: String::new(),
                ratio: 0.0,
                counts: String::new(),
                done: false,
                review: Vec::new(),
                error: None,
            };
        }
        ui.set_batch_running(true);
        ui.set_batch_progress(0.0);
        ui.set_batch_counts("분석 시작…".into());
        let bp2 = bp.clone();
        std::thread::spawn(move || {
            let engine = batch::default_engine();
            let run = (|| -> Result<batch::BatchReport, String> {
                let db = Db::open(&db_path).map_err(|e| e.to_string())?;
                let bp3 = bp2.clone();
                batch::process_folder(&db, Path::new(&folder), &*engine, |name, ratio, counts| {
                    let mut p = bp3.lock().unwrap_or_else(|e| e.into_inner());
                    p.current = name.to_string();
                    p.ratio = ratio as f32;
                    p.counts = format!(
                        "파일 {}장 · 군집 {}개 · 자동매칭 {}건 · 첨부 {}장 · 검수 {}건",
                        counts.total_files,
                        counts.clusters,
                        counts.auto_matched,
                        counts.photos_attached,
                        counts.review_needed
                    );
                })
                .map_err(|e| e.to_string())
            })();
            let mut p = bp2.lock().unwrap_or_else(|e| e.into_inner());
            match run {
                Ok(report) => {
                    p.current = "완료".to_string();
                    p.counts = format!(
                        "파일 {}장 · 군집 {}개 · 자동매칭 {}건 · 첨부 {}장 · 검수 {}건",
                        report.counts.total_files,
                        report.counts.clusters,
                        report.counts.auto_matched,
                        report.counts.photos_attached,
                        report.counts.review_needed
                    );
                    p.review = report.review;
                    p.done = true;
                    p.ratio = 1.0;
                }
                Err(e) => {
                    p.error = Some(e);
                    p.done = true;
                }
            }
        });
    });

    // 2탭: 사진 파일 여러 장 직접 선택하여 바로 AI 일괄 분석
    let sh = shared.clone();
    let bp = batch_prog.clone();
    let ui_w = ui.as_weak();
    ui.on_pick_batch_files(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_batch_running() {
            return;
        }
        let Some(paths) = rfd::FileDialog::new()
            .set_title("AI 일괄 분석할 사진 파일 여러 장 선택")
            .add_filter("이미지 파일", &["jpg", "jpeg", "png", "webp", "bmp"])
            .pick_files()
        else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        let db_path = {
            let mut shg = lock_shared(&sh);
            let p = match &shg.db {
                Some(db) => db.path.clone(),
                None => {
                    log(&ui, &mut shg, "열린 DB가 없습니다. 1탭에서 DB를 먼저 여세요.");
                    return;
                }
            };
            log(
                &ui,
                &mut shg,
                &format!("선택한 사진 {}장 AI 일괄 분석 시작", paths.len()),
            );
            p
        };
        {
            let mut p = bp.lock().unwrap_or_else(|e| e.into_inner());
            *p = BatchProgress {
                current: String::new(),
                ratio: 0.0,
                counts: String::new(),
                done: false,
                review: Vec::new(),
                error: None,
            };
        }
        ui.set_batch_running(true);
        ui.set_batch_progress(0.0);
        ui.set_batch_counts("분석 시작…".into());
        let bp2 = bp.clone();
        std::thread::spawn(move || {
            let engine = batch::default_engine();
            let run = (|| -> Result<batch::BatchReport, String> {
                let db = Db::open(&db_path).map_err(|e| e.to_string())?;
                let photo_files: Vec<batch::PhotoFile> = paths
                    .iter()
                    .filter(|p| school_core::image_proc::is_image_path(p))
                    .map(|p| {
                        let exif = school_core::image_proc::read_exif(p);
                        batch::PhotoFile {
                            file_name: p
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_default(),
                            captured_at: exif.captured_at,
                            path: p.clone(),
                        }
                    })
                    .collect();
                let bp3 = bp2.clone();
                batch::process_photo_files(&db, &photo_files, &*engine, |name, ratio, counts| {
                    let mut p = bp3.lock().unwrap_or_else(|e| e.into_inner());
                    p.current = name.to_string();
                    p.ratio = ratio as f32;
                    p.counts = format!(
                        "파일 {}장 · 군집 {}개 · 자동매칭 {}건 · 첨부 {}장 · 검수 {}건",
                        counts.total_files,
                        counts.clusters,
                        counts.auto_matched,
                        counts.photos_attached,
                        counts.review_needed
                    );
                })
                .map_err(|e| e.to_string())
            })();
            let mut p = bp2.lock().unwrap_or_else(|e| e.into_inner());
            match run {
                Ok(report) => {
                    p.current = "완료".to_string();
                    p.counts = format!(
                        "파일 {}장 · 군집 {}개 · 자동매칭 {}건 · 첨부 {}장 · 검수 {}건",
                        report.counts.total_files,
                        report.counts.clusters,
                        report.counts.auto_matched,
                        report.counts.photos_attached,
                        report.counts.review_needed
                    );
                    p.review = report.review;
                    p.done = true;
                    p.ratio = 1.0;
                }
                Err(e) => {
                    p.error = Some(e);
                    p.done = true;
                }
            }
        });
    });

    // ---------- 3탭 콜백 (검수·수동 연결) ----------
    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_select_review(move |idx: i32| {
        let Some(ui) = ui_w.upgrade() else { return };
        let shg = lock_shared(&sh);
        load_review_selection(&ui, &shg, idx);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_pick_candidate(move |cand_no: i32| {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let item_idx = ui.get_selected_review();
        if item_idx < 0 {
            log(&ui, &mut shg, "먼저 검수 목록에서 항목을 선택하세요.");
            return;
        }
        let i = item_idx as usize;
        let Some(item) = shg.review.get(i).cloned() else { return };
        let n = (cand_no - 1) as usize;
        let Some((manage_no, _name, _score)) = item.candidates.get(n).cloned() else {
            log(&ui, &mut shg, "후보를 찾을 수 없습니다.");
            return;
        };
        let res = shg
            .db
            .as_ref()
            .map(|db| batch::attach_review_item(db, &item, &manage_no));
        match res {
            Some(Ok(cnt)) => {
                shg.review.remove(i);
                let next_idx = if shg.review.is_empty() {
                    -1
                } else {
                    (i.min(shg.review.len() - 1)) as i32
                };
                log(
                    &ui,
                    &mut shg,
                    &format!("검수 확정: {} -> {} ({}장 연결)", item.file_name, manage_no, cnt),
                );
                refresh_review(&ui, &shg);
                ui.set_selected_review(next_idx);
                load_review_selection(&ui, &shg, next_idx);
            }
            Some(Err(e)) => log(&ui, &mut shg, &format!("연결 실패: {e}")),
            None => {
                log(&ui, &mut shg, "열린 DB가 없습니다.");
                return;
            }
        }
        refresh_summary(&ui, &shg);
        refresh_assets(&ui, &mut shg);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_hold_review(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let idx = ui.get_selected_review();
        if idx < 0 || (idx as usize) >= shg.review.len() {
            return;
        }
        let i = idx as usize;
        let name = shg.review[i].file_name.clone();
        shg.review.remove(i);
        let next_idx = if shg.review.is_empty() {
            -1
        } else {
            (i.min(shg.review.len() - 1)) as i32
        };
        log(&ui, &mut shg, &format!("보류(큐에서 제거): {name}"));
        refresh_review(&ui, &shg);
        ui.set_selected_review(next_idx);
        load_review_selection(&ui, &shg, next_idx);
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_manual_search(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let filter = SearchFilter {
            query: ui.get_manual_query().to_string(),
            limit: 40,
            ..Default::default()
        };
        let res = shg.db.as_ref().map(|db| db.search(&filter));
        match res {
            Some(Ok(r)) => {
                let today = chrono::Local::now().date_naive();
                let mut nos: Vec<String> = r.rows.iter().map(|a| a.asset_manage_no.clone()).collect();
                let mut rows: Vec<StandardListViewItem> = r
                    .rows
                    .iter()
                    .map(|a| {
                        format_asset_list_item(
                            a,
                            r.photo_counts.get(&a.asset_manage_no).copied().unwrap_or(0),
                            None,
                            today,
                        )
                    })
                    .collect();
                for rel in &r.related_rows {
                    nos.push(rel.asset.asset_manage_no.clone());
                    rows.push(format_asset_list_item(
                        &rel.asset,
                        r.photo_counts
                            .get(&rel.asset.asset_manage_no)
                            .copied()
                            .unwrap_or(0),
                        Some(&rel.reason),
                        today,
                    ));
                }
                shg.manual_nos = nos;
                shg.manual_selected = None;
                ui.set_selected_manual_index(-1);
                ui.set_manual_selected_text("목록에서 연결할 물품을 선택하세요.".into());
                ui.set_manual_results(ModelRc::new(VecModel::from(rows)));
            }
            Some(Err(e)) => log(&ui, &mut shg, &format!("수동 검색 실패: {e}")),
            None => log(&ui, &mut shg, "열린 DB가 없습니다."),
        }
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_manual_select(move |idx: i32| {
        let Some(ui) = ui_w.upgrade() else { return };
        if idx < 0 {
            return;
        }
        let mut shg = lock_shared(&sh);
        let Some(no) = shg.manual_nos.get(idx as usize).cloned() else {
            return;
        };
        shg.manual_selected = Some(no.clone());
        let name = shg
            .db
            .as_ref()
            .and_then(|db| db.get_asset(&no).ok().flatten())
            .map(|a| a.item_name)
            .unwrap_or_default();
        ui.set_manual_selected_text(format!("선택됨: {no} ({name})").into());
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_manual_attach(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let review_idx = ui.get_selected_review();
        if review_idx < 0 {
            log(&ui, &mut shg, "검수 항목을 먼저 선택하세요.");
            return;
        }
        let i = review_idx as usize;
        let Some(item) = shg.review.get(i).cloned() else {
            log(&ui, &mut shg, "선택한 검수 항목이 없습니다.");
            return;
        };
        let Some(no) = shg.manual_selected.clone() else {
            log(&ui, &mut shg, "수동 연결할 물품을 검색해 선택하세요.");
            return;
        };
        let res = shg
            .db
            .as_ref()
            .map(|db| batch::attach_review_item(db, &item, &no));
        match res {
            Some(Ok(cnt)) => {
                shg.review.remove(i);
                let next_idx = if shg.review.is_empty() {
                    -1
                } else {
                    (i.min(shg.review.len() - 1)) as i32
                };
                log(
                    &ui,
                    &mut shg,
                    &format!("수동 연결 완료: {} -> {} ({}장)", item.file_name, no, cnt),
                );
                refresh_review(&ui, &shg);
                ui.set_selected_review(next_idx);
                load_review_selection(&ui, &shg, next_idx);
            }
            Some(Err(e)) => log(&ui, &mut shg, &format!("수동 연결 실패: {e}")),
            None => {
                log(&ui, &mut shg, "열린 DB가 없습니다.");
                return;
            }
        }
        refresh_summary(&ui, &shg);
        refresh_assets(&ui, &mut shg);
    });

    // ---------- 4탭 콜백 (내보내기·일괄 상태 전환) ----------
    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_bulk_mark_disposal(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let mut shg = lock_shared(&sh);
        let res = shg
            .db
            .as_ref()
            .map(|db| db.mark_photo_unchecked_as_disposal());
        match res {
            Some(Ok(n)) => log(
                &ui,
                &mut shg,
                &format!("사진이 첨부된 미확인 물품 {n}건을 '불용대상'으로 일괄 전환했습니다."),
            ),
            Some(Err(e)) => log(&ui, &mut shg, &format!("일괄 전환 실패: {e}")),
            None => log(&ui, &mut shg, "열린 DB가 없습니다."),
        }
        refresh_summary(&ui, &shg);
        refresh_assets(&ui, &mut shg);
        refresh_location_stats(&ui, &shg);
    });

    let ui_w = ui.as_weak();
    ui.on_browse_template(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = pick_file("HWPX 양식 선택", "HWPX", &["hwpx"]) {
            ui.set_template_path(p.to_string_lossy().to_string().into());
        }
    });

    let ui_w = ui.as_weak();
    ui.on_browse_out(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = rfd::FileDialog::new().set_title("출력 폴더 선택").pick_folder() {
            ui.set_out_folder(p.to_string_lossy().to_string().into());
        }
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_generate_hwpx(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        let db_path = {
            let mut shg = lock_shared(&sh);
            match &shg.db {
                Some(db) => db.path.clone(),
                None => {
                    log(&ui, &mut shg, "열린 DB가 없습니다.");
                    return;
                }
            }
        };
        let tpl = ui.get_template_path().to_string();
        let out_dir = ui.get_out_folder().to_string();
        let mode = hwpx_mode(&ui);
        let photo_only = ui.get_photo_only();
        let meta = HwpxMeta {
            org: ui.get_org_name().to_string(),
            title: ui.get_doc_title().to_string(),
            date: ui.get_survey_date().to_string(),
            dept: ui.get_dept_name().to_string(),
            name: String::new(),
            usage: ui.get_usage_name().to_string(),
            account: ui.get_account_name().to_string(),
            opinion: ui.get_opinion_name().to_string(),
            unit: ui.get_unit_name().to_string(),
            amount_unit: ui.get_amount_unit().to_string(),
            replace_from: ui.get_replace_from().to_string(),
        };
        ui.set_busy(true);
        let sh_bg = sh.clone();
        let ui_bg = ui.as_weak();
        std::thread::spawn(move || {
            let res = (|| -> Result<Vec<String>, String> {
                let db = Db::open(&db_path).map_err(|e| e.to_string())?;
                // 사용자가 편집한 학교명·양식 설정을 DB 메타에 저장해 다음 실행 시 유지
                let _ = db.meta_set("기관명", &meta.org);
                let _ = db.meta_set("hwpx_title", &meta.title);
                let _ = db.meta_set("hwpx_dept", &meta.dept);
                let _ = db.meta_set("hwpx_usage", &meta.usage);
                let _ = db.meta_set("hwpx_account", &meta.account);
                let _ = db.meta_set("hwpx_opinion", &meta.opinion);
                let _ = db.meta_set("hwpx_unit", &meta.unit);
                school_core::hwpx::write_hwpx_files(
                    &db,
                    Path::new(&tpl),
                    Path::new(&out_dir),
                    &mode,
                    photo_only,
                    &meta,
                )
                .map_err(|e| e.to_string())
            })();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_bg.upgrade() {
                    ui.set_busy(false);
                    let mut shg = lock_shared(&sh_bg);
                    match res {
                        Ok(files) if files.is_empty() => {
                            log(
                                &ui,
                                &mut shg,
                                "HWPX 출력 대상이 없습니다. 필터 조건(예: 불용대상만/사진 있는 물품만)을 확인하세요.",
                            );
                        }
                        Ok(files) => {
                            for f in &files {
                                log(&ui, &mut shg, &format!("HWPX 생성 완료: {f}"));
                            }
                        }
                        Err(e) => log(&ui, &mut shg, &format!("HWPX 생성 실패: {e}")),
                    }
                }
            });
        });
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_export_xlsx(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        let db_path = {
            let mut shg = lock_shared(&sh);
            match &shg.db {
                Some(db) => db.path.clone(),
                None => {
                    log(&ui, &mut shg, "열린 DB가 없습니다.");
                    return;
                }
            }
        };
        let out_dir = ui.get_out_folder().to_string();
        let fname = format!("물품실사_결과_{}.xlsx", chrono_today_compact());
        let out_path = Path::new(&out_dir).join(&fname);
        let mode = hwpx_mode(&ui);
        let photo_only = ui.get_photo_only();
        ui.set_busy(true);
        let sh_bg = sh.clone();
        let ui_bg = ui.as_weak();
        std::thread::spawn(move || {
            let res = (|| -> Result<usize, String> {
                let db = Db::open(&db_path).map_err(|e| e.to_string())?;
                school_core::export::export_result_xlsx(&db, &mode, photo_only, &out_path)
                    .map_err(|e| e.to_string())
            })();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_bg.upgrade() {
                    ui.set_busy(false);
                    let mut shg = lock_shared(&sh_bg);
                    match res {
                        Ok(n) => log(
                            &ui,
                            &mut shg,
                            &format!("결과 엑셀 출력 완료: {} ({n}건)", out_path.display()),
                        ),
                        Err(e) => log(&ui, &mut shg, &format!("엑셀 출력 실패: {e}")),
                    }
                }
            });
        });
    });

    let sh = shared.clone();
    let ui_w = ui.as_weak();
    ui.on_refresh_stats(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        let shg = lock_shared(&sh);
        refresh_location_stats(&ui, &shg);
    });

    // 배치 진행 폴링 타이머
    let timer = Timer::default();
    let bp = batch_prog.clone();
    let sh = shared.clone();
    let ui_w = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if !ui.get_batch_running() {
            return;
        }
        let (ratio, counts, review, error) = {
            let mut p = bp.lock().unwrap_or_else(|e| e.into_inner());
            if !p.done {
                ui.set_batch_current(p.current.clone().into());
                ui.set_batch_progress(p.ratio);
                ui.set_batch_counts(p.counts.clone().into());
                return;
            }
            (
                p.ratio,
                p.counts.clone(),
                std::mem::take(&mut p.review),
                p.error.clone(),
            )
        };
        ui.set_batch_progress(ratio);
        ui.set_batch_counts(counts.into());
        ui.set_batch_running(false);
        let mut shg = lock_shared(&sh);
        if let Some(e) = error {
            log(&ui, &mut shg, &format!("AI 일괄 분석 실패: {e}"));
        } else {
            shg.review = review;
            let rev_len = shg.review.len();
            refresh_summary(&ui, &shg);
            refresh_review(&ui, &shg);
            if rev_len > 0 {
                ui.set_selected_review(0);
                load_review_selection(&ui, &shg, 0);
            }
            refresh_assets(&ui, &mut shg);
            log(
                &ui,
                &mut shg,
                &format!("AI 일괄 분석 완료 — 검수 큐 {rev_len}건 (3탭 확인)"),
            );
        }
    });

    ui.run().unwrap();
}

fn default_engine_note() -> String {
    format!(
        "OCR: {}\n의미검색: {}",
        batch::default_engine().status_note(),
        school_core::semantic::default_semantic_engine().status_note()
    )
}

fn find_default_template() -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            dirs.push(d.join("assets"));
            if let Some(root) = d.parent().and_then(|p| p.parent()) {
                dirs.push(root.join("assets"));
            }
        }
    }
    dirs.push(PathBuf::from("assets"));
    for cand in dirs {
        if let Ok(rd) = std::fs::read_dir(&cand) {
            let mut hwpxs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .map(|x| x.to_string_lossy().eq_ignore_ascii_case("hwpx"))
                        .unwrap_or(false)
                })
                .collect();
            hwpxs.sort();
            if let Some(first) = hwpxs.into_iter().next() {
                return Some(first);
            }
        }
    }
    None
}

fn chrono_today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn chrono_today_compact() -> String {
    chrono_today().replace('-', "")
}
