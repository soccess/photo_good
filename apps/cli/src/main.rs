//! school-cli: GUI 없이 코어 기능(DB 동기화·검색·일괄매칭·HWPX·서버)을 검증/운영한다.
//!
//! 사용 예:
//!   school-cli init-db --xlsx 물품보유현황.xlsx --db school_assets.db
//!   school-cli stats --db school_assets.db
//!   school-cli search --db school_assets.db --q 예취기
//!   school-cli scan --db school_assets.db --folder C:\photos
//!   school-cli hwpx --db school_assets.db --template 양식.hwpx --out-dir out --mode disposal
//!   school-cli serve --db school_assets.db --addr 0.0.0.0:8080 --pin 1234

use anyhow::{Context, Result};
use school_core::batch::{self, default_engine};
use school_core::hwpx::{self, HwpxMeta, HwpxMode};
use school_core::image_proc::process_image_file;
use school_core::model::SearchFilter;
use school_core::{xlsx, Db};
use std::path::{Path, PathBuf};

fn args() -> Vec<String> {
    std::env::args().skip(1).collect()
}

fn opt<'a>(a: &'a [String], key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    for (i, tok) in a.iter().enumerate() {
        if let Some(val) = tok.strip_prefix(&prefix) {
            return Some(val);
        }
        if tok == key {
            if let Some(next) = a.get(i + 1) {
                if !next.starts_with("--") {
                    return Some(next.as_str());
                }
            }
            return None;
        }
    }
    None
}

fn db_path(a: &[String]) -> PathBuf {
    PathBuf::from(opt(a, "--db").unwrap_or("school_assets.db"))
}

fn mode_of(a: &[String]) -> HwpxMode {
    match opt(a, "--mode").unwrap_or("all") {
        "disposal" => HwpxMode::Disposal,
        "done" => HwpxMode::Done,
        "unchecked" => HwpxMode::Unchecked,
        other => {
            if let Some(loc) = other.strip_prefix("loc:") {
                HwpxMode::Location(loc.to_string())
            } else {
                HwpxMode::All
            }
        }
    }
}

fn open_db(a: &[String]) -> Result<Db> {
    Db::open(&db_path(a))
        .with_context(|| format!("DB 열기 실패: {}", db_path(a).display()))
}

fn main() -> Result<()> {
    let a = args();
    let cmd = a.first().map(|s| s.as_str()).unwrap_or("help");
    match cmd {
        "help" | "--help" | "-h" => {
            println!("school-cli init-db|stats|search|suggest|attach|scan|ocr|hwpx|export-xlsx|serve|status");
            println!("  status               (OCR·의미검색 ONNX 모델 및 Tailscale Funnel 준비 상태 점검)");
            println!("  ocr --image <사진>   (QR/PP-OCRv5 판독 텍스트만 출력, 엔진 상태 표시)");
            println!("  stats [--db ...]");
            println!("  search --q <검색어> [--status 미확인] [--loc 장소] [--eligible eligible|not_yet|unknown] [--limit 60] [--db ...]");
            println!("  suggest --q <품명 일부·초성·오타·유의어> [--limit 10] [--db ...]  (연관·의미유사 품명 추천)");
            println!("  attach --no <관리번호> --image <사진> [--role 물품전체] [--status 운용중]");
            println!("  scan --folder <사진폴더> [--db ...]");
            println!("  hwpx --template <불용양식.hwpx> --out-dir <폴더> [--mode all|disposal|done|unchecked|loc:장소] [--photo-only] [--org 학교명] [--title 문서제목] [--dept 부서] [--date 2026-12-12] [--usage 사용용도] [--account 교육비특별회계] [--opinion 폐기] [--unit 개] [--amount-unit \"(금액단위 : 원)\"] [--replace-from 기존학교명]");
            println!("  export-xlsx --out <결과.xlsx> [--mode ...] [--photo-only]");
            println!("  serve [--addr 0.0.0.0:8080] [--pin 1234] [--serve | --funnel]");
            Ok(())
        }
        "status" => {
            let ocr = default_engine();
            let sem = school_core::semantic::default_semantic_engine();
            let ts = school_web::netinfo::probe_tailscale();
            println!("[OCR] {}", ocr.status_note());
            println!("[의미검색] {}", sem.status_note());
            println!("[Tailscale] {}", ts.summary());
            if let Some(url) = ts.https_url() {
                println!("  HTTPS 주소: {url}");
            }
            Ok(())
        }
        "init-db" => {
            let xlsx_path = opt(&a, "--xlsx").context("--xlsx <물품등록현황.xlsx> 필요")?;
            let db = open_db(&a)?;
            let report = xlsx::sync_xlsx(&db, Path::new(xlsx_path))?;
            println!(
                "동기화 완료: {} (신규 {} / 갱신 {} / 제외 {} / 기관 {})",
                report.source_file, report.inserted, report.updated, report.excluded, report.org
            );
            println!("DB: {}", db_path(&a).display());
            Ok(())
        }
        "stats" => {
            let db = open_db(&a)?;
            let s = db.stats()?;
            println!(
                "전체 {}건 · 사진 {}장(물품 {}건)",
                s.total, s.photos, s.photo_assets
            );
            println!(
                "보유기간 판정: ★불용가능(내용연수 경과) {}건 · 불용불가(미경과) {}건 · 연수미지정 {}건",
                s.eligible_disposal, s.not_yet_disposal, s.unknown_disposal
            );
            for st in ["미확인", "운용중", "불용대상", "위치변경"] {
                println!("  {}: {}", st, s.by_status.get(st).copied().unwrap_or(0));
            }
            Ok(())
        }
        "search" => {
            let db = open_db(&a)?;
            let filter = SearchFilter {
                query: opt(&a, "--q").unwrap_or("").to_string(),
                status: opt(&a, "--status").unwrap_or("").to_string(),
                location: opt(&a, "--loc").unwrap_or("").to_string(),
                eligibility: opt(&a, "--eligible").unwrap_or("").to_string(),
                worker: opt(&a, "--worker").unwrap_or("").to_string(),
                limit: opt(&a, "--limit").and_then(|v| v.parse().ok()).unwrap_or(60),
                offset: 0,
            };
            let r = db.search(&filter)?;
            println!(
                "검색 결과 {}건 (표시 {}) [의미검색: {}]",
                r.total,
                r.rows.len(),
                if r.semantic_mode.is_empty() { "-" } else { &r.semantic_mode }
            );
            for row in &r.rows {
                let elig = r
                    .disposal_checks
                    .get(&row.asset_manage_no)
                    .map(|c| c.short_text.as_str())
                    .unwrap_or("연수미지정");
                println!(
                    "  {} [{}] | {} | {} | {} | {}원",
                    row.item_name, elig, row.asset_manage_no, row.location, row.status, row.acq_price
                );
            }
            if !r.related_rows.is_empty() {
                println!("--- 의미 유사 / 연관 물품 {}건 ---", r.related_rows.len());
                for rel in &r.related_rows {
                    let row = &rel.asset;
                    println!(
                        "  [{} {:.0}%] {} | {} | {} | {}",
                        rel.reason,
                        rel.score * 100.0,
                        row.asset_manage_no,
                        row.item_name,
                        row.location,
                        row.status
                    );
                }
            }
            Ok(())
        }
        "suggest" => {
            let db = open_db(&a)?;
            let q = opt(&a, "--q").unwrap_or("");
            let limit: usize = opt(&a, "--limit").and_then(|v| v.parse().ok()).unwrap_or(10);
            let t0 = std::time::Instant::now();
            let items = db.suggest_names(q, limit)?;
            let elapsed = t0.elapsed();
            println!(
                "연관 품명 {}건 (검색 시간 {:.2}ms):",
                items.len(),
                elapsed.as_secs_f64() * 1000.0
            );
            for it in &items {
                println!(
                    "  [{} {:.0}%] {} | {}건 | {} | {}",
                    it.reason,
                    it.score * 100.0,
                    it.item_name,
                    it.count,
                    it.locations.join(", "),
                    it.spec
                );
            }
            Ok(())
        }
        "attach" => {
            let db = open_db(&a)?;
            let no = opt(&a, "--no").context("--no <물품관리번호> 필요")?;
            let image = opt(&a, "--image").context("--image <사진파일> 필요")?;
            let role = opt(&a, "--role").unwrap_or("물품전체");
            if !school_core::model::is_valid_role(role) {
                anyhow::bail!("허용되지 않은 --role 값입니다: {role} (물품전체|스티커근접|파손증빙)");
            }
            if let Some(st) = opt(&a, "--status") {
                if !school_core::model::is_valid_status(st) {
                    anyhow::bail!("허용되지 않은 --status 값입니다: {st} (미확인|운용중|불용대상|위치변경)");
                }
            }
            if db.get_asset(no)?.is_none() {
                anyhow::bail!("DB에서 물품관리번호 '{no}'를 찾을 수 없습니다.");
            }
            let p = process_image_file(Path::new(image))?;
            db.add_processed_photo(no, role, &p, "", "수동첨부", None)?;
            if let Some(st) = opt(&a, "--status") {
                db.update_asset_fields(no, Some(st), None, None)?;
            }
            println!("사진 첨부 완료: {no} ({role}) {}x{}", p.width, p.height);
            Ok(())
        }
        "scan" => {
            let db = open_db(&a)?;
            let folder = opt(&a, "--folder").context("--folder <사진 폴더> 필요")?;
            let engine = default_engine();
            println!("엔진: {}", engine.status_note());
            let report = batch::process_folder(&db, Path::new(folder), &*engine, |name, ratio, counts| {
                if (ratio * 20.0) as i32 % 2 == 0 {
                    eprint!("\r[{:.0}%] {} (자동매칭 {}, 검수 {}) ", ratio * 100.0, name, counts.auto_matched, counts.review_needed);
                }
            })?;
            eprintln!();
            let c = &report.counts;
            println!(
                "완료: 파일 {}장 / 군집 {}개 / 자동매칭 {}건 / 첨부 {}장 / 검수필요 {}건",
                c.total_files, c.clusters, c.auto_matched, c.photos_attached, c.review_needed
            );
            for item in &report.review {
                println!(
                    "  검수필요: {} — {} (후보 {})",
                    item.file_name,
                    item.reason,
                    item.candidates
                        .iter()
                        .map(|(n, nm, s)| format!("{n} {nm} {:.0}%", s * 100.0))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            Ok(())
        }
        "ocr" => {
            let image = opt(&a, "--image").context("--image <사진> 필요")?;
            let engine = default_engine();
            println!("엔진: {} — {}", engine.name(), engine.status_note());
            let dec = school_core::image_proc::decode_oriented_file(Path::new(image))?;
            match engine.recognize_image(Path::new(image), &dec.image) {
                Some(out) => {
                    let (is_st, _pk, role, reason) =
                        batch::classify_photo_by_ai(Some(&out), 0.0, image);
                    println!(
                        "AI분류: {} (역할: {}, 회전: {}°, ROI크롭: {}, 사유: {})",
                        if is_st { "스티커 사진" } else { "비-스티커 사진" },
                        role,
                        out.used_rotation_deg,
                        out.used_roi_crop,
                        reason
                    );
                    if !out.parsed.class_nos_8_8.is_empty() || !out.parsed.acq_dates.is_empty() {
                        println!(
                            "추출필드: 분류번호={:?}, 취득일={:?}, 호수={:?}, 금액={:?}, 모델={:?}",
                            out.parsed.class_nos_8_8,
                            out.parsed.acq_dates,
                            out.parsed.room_numbers,
                            out.parsed.prices,
                            out.parsed.model_tokens
                        );
                    }
                    println!("판독 결과:\n{}", out.text);
                }
                None => println!("판독 결과 없음 (QR/OCR 미인식)"),
            }
            Ok(())
        }
        "hwpx" => {
            let db = open_db(&a)?;
            let tpl = opt(&a, "--template").context("--template <양식.hwpx> 필요")?;
            let out_dir = opt(&a, "--out-dir").unwrap_or(".");
            let meta = HwpxMeta {
                org: opt(&a, "--org").unwrap_or("").to_string(),
                title: opt(&a, "--title").unwrap_or("").to_string(),
                date: opt(&a, "--date").unwrap_or("").to_string(),
                dept: opt(&a, "--dept").unwrap_or("").to_string(),
                name: opt(&a, "--name").unwrap_or("").to_string(),
                usage: opt(&a, "--usage").unwrap_or("").to_string(),
                account: opt(&a, "--account").unwrap_or("").to_string(),
                opinion: opt(&a, "--opinion").unwrap_or("").to_string(),
                unit: opt(&a, "--unit").unwrap_or("").to_string(),
                amount_unit: opt(&a, "--amount-unit").unwrap_or("").to_string(),
                replace_from: opt(&a, "--replace-from").unwrap_or("").to_string(),
            };
            let meta = if !meta.org.is_empty() {
                meta
            } else {
                HwpxMeta {
                    org: db.meta_get("기관명")?,
                    ..meta
                }
            };
            let photo_only = a.iter().any(|x| x == "--photo-only");
            let written = hwpx::write_hwpx_files(
                &db,
                Path::new(tpl),
                Path::new(out_dir),
                &mode_of(&a),
                photo_only,
                &meta,
            )?;
            if written.is_empty() {
                println!("출력 대상 물품이 없습니다.");
            } else {
                for w in &written {
                    println!("생성: {w}");
                }
            }
            Ok(())
        }
        "export-xlsx" => {
            let db = open_db(&a)?;
            let out = opt(&a, "--out").context("--out <결과.xlsx> 필요")?;
            let photo_only = a.iter().any(|x| x == "--photo-only");
            let n = school_core::export::export_result_xlsx(
                &db,
                &mode_of(&a),
                photo_only,
                Path::new(out),
            )?;
            println!("결과 엑셀 출력: {out} ({n}건)");
            Ok(())
        }
        "serve" => {
            let use_funnel = a.iter().any(|x| x == "--funnel");
            let use_serve = a.iter().any(|x| x == "--serve");
            let tunnel_mode = if use_funnel {
                school_web::netinfo::TunnelMode::TailscaleFunnel
            } else if use_serve {
                school_web::netinfo::TunnelMode::TailscaleServe
            } else {
                school_web::netinfo::TunnelMode::LocalOnly
            };
            // Tailscale Serve/Funnel 모드에서는 기본적으로 127.0.0.1에만 바인딩해 LAN 직접 접근 차단
            let default_addr = if tunnel_mode == school_web::netinfo::TunnelMode::LocalOnly {
                "0.0.0.0:8080"
            } else {
                "127.0.0.1:8080"
            };
            let addr_str = opt(&a, "--addr").unwrap_or(default_addr).to_string();
            let addr: std::net::SocketAddr =
                addr_str.parse().context("주소 파싱 실패 (예: 127.0.0.1:8080)")?;
            let mut pin = opt(&a, "--pin").unwrap_or("").trim().to_string();
            if tunnel_mode == school_web::netinfo::TunnelMode::TailscaleFunnel && pin.is_empty() {
                pin = school_web::netinfo::generate_random_pin();
                println!("⚠️  Funnel 외부 공개 보안 보호: PIN이 지정되지 않아 임시 6자리 PIN을 자동 생성했습니다 → PIN: {pin}");
            }
            let db = open_db(&a)?;
            let std_listener = std::net::TcpListener::bind(addr)
                .with_context(|| format!("포트 바인딩 실패: {addr}"))?;
            let state = school_web::AppState::new(db, None);
            state.set_pin(&pin);
            let _tunnel = match school_web::netinfo::TailscaleTunnel::start(tunnel_mode, addr.port()) {
                Ok(t) => {
                    if let Some(ref tun) = t {
                        println!(
                            "Tailscale 터널 활성 ({}): {}",
                            tun.mode.label(),
                            tun.public_url
                        );
                    }
                    t
                }
                Err(e) => anyhow::bail!("Tailscale 터널 시작 실패: {e}"),
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            println!("http://{addr}/ 에서 모바일 웹 클라이언트 서빙 중 (Ctrl+C 중단 시 터널 자동 해제)");
            rt.block_on(async move {
                school_web::serve_with_std_listener(state, std_listener, async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await
            })
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            // _tunnel Drop 시 Tailscale Serve/Funnel 자동 해제
            Ok(())
        }
        other => {
            anyhow::bail!("알 수 없는 명령: {other} (help 참조)");
        }
    }
}
