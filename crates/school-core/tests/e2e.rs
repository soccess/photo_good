//! 실제 학교 엑셀·HWPX 양식 파일이 있을 때만 도는 통합 검증.
//! 파일이 없으면 조용히 통과한다(CI 등 다른 환경 호환).

use school_core::db::Db;
use school_core::hwpx::{self, HwpxMeta, HwpxMode};
use school_core::image_proc::process_image_bytes;
use school_core::model::{SearchFilter, ROLE_WHOLE, STATUS_DISPOSAL};
use school_core::xlsx;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn find_xlsx() -> Option<PathBuf> {
    let rd = std::fs::read_dir(repo_root()).ok()?;
    let mut names: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .map(|x| x.to_string_lossy().eq_ignore_ascii_case("xlsx"))
                .unwrap_or(false)
        })
        .collect();
    names.sort();
    names.into_iter().next()
}

fn find_hwpx_template() -> Option<PathBuf> {
    let dir = repo_root().join("assets");
    let rd = std::fs::read_dir(dir).ok()?;
    rd.flatten()
        .map(|e| e.path())
        .find(|p| {
            p.extension()
                .map(|x| x.to_string_lossy().eq_ignore_ascii_case("hwpx"))
                .unwrap_or(false)
        })
}

fn temp_db_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "school_core_e2e_{tag}_{}.db",
        std::process::id()
    ))
}

#[test]
fn real_excel_sync_and_search() {
    let Some(xlsx_path) = find_xlsx() else {
        eprintln!("xlsx 없음 — 건너뜀");
        return;
    };
    let db_path = temp_db_path("sync");
    let _ = std::fs::remove_file(&db_path);
    let db = Db::open(&db_path).unwrap();
    let report = xlsx::sync_xlsx(&db, &xlsx_path).unwrap();
    eprintln!("싱크: {report:?}");
    assert!(report.total_rows > 2000, "행 수 {}", report.total_rows);
    assert_eq!(report.inserted, report.total_rows);
    assert!(!report.org.is_empty(), "기관명 탐지 실패");

    // 재동기화: 전부 갱신으로 처리되고 행 수는 그대로
    let report2 = xlsx::sync_xlsx(&db, &xlsx_path).unwrap();
    assert_eq!(report2.inserted, 0);
    assert_eq!(report2.updated, report.total_rows);

    // 구 앱 검증값과 동일하게: '예취기' 검색 3건 (PROGRESS.md 기록)
    let res = db
        .search(&SearchFilter {
            query: "예취기".into(),
            limit: 60,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.total, 3, "예취기 검색 결과 {}", res.total);
    // 연관 품명 추천: 오타 쿼리에서도 예취기(3건)가 떠야 한다
    let sug = db.suggest_names("예취미", 10).unwrap();
    assert!(
        sug.iter().any(|s| s.item_name == "예취기" && s.count == 3),
        "추천 결과: {sug:?}"
    );
    assert_eq!(db.stats().unwrap().total, report.total_rows);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
}

#[test]
fn hwpx_generation_structure() {
    let (Some(xlsx_path), Some(tpl_path)) = (find_xlsx(), find_hwpx_template()) else {
        eprintln!("xlsx/HWPX 양식 없음 — 건너뜀");
        return;
    };
    let db_path = temp_db_path("hwpx");
    let _ = std::fs::remove_file(&db_path);
    let db = Db::open(&db_path).unwrap();
    xlsx::sync_xlsx(&db, &xlsx_path).unwrap();
    let all = db.all_assets().unwrap();
    assert!(all.len() > 2);

    // 합성 JPEG 1장 생성 후 첫 물품에 불용대상+사진 2장 부착
    let mut jpeg = Vec::new();
    {
        let img = image::DynamicImage::new_rgb8(640, 480);
        let mut cur = Cursor::new(&mut jpeg);
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 85)
            .encode_image(&img.to_rgb8())
            .unwrap();
    }
    let processed = process_image_bytes(&jpeg).unwrap();
    let target = &all[0];
    db.update_asset_fields(
        &target.asset_manage_no,
        Some(STATUS_DISPOSAL),
        None,
        Some("노후화로 수리 불가"),
    )
    .unwrap();
    db.add_photo(
        &target.asset_manage_no,
        ROLE_WHOLE,
        &processed.bytes,
        &processed.thumb_bytes,
        "image/jpeg",
        processed.width as i64,
        processed.height as i64,
        "",
        "수동첨부",
        None,
        "",
    )
    .unwrap();
    db.add_photo(
        &target.asset_manage_no,
        "파손증빙",
        &processed.bytes,
        &processed.thumb_bytes,
        "image/jpeg",
        processed.width as i64,
        processed.height as i64,
        "",
        "수동첨부",
        None,
        "",
    )
    .unwrap();

    // 불용대상 + 사진만: 1건이어야 한다 (사진은 필터용으로만 쓰이고 양식에는 들어가지 않음)
    let tpl = std::fs::read(&tpl_path).unwrap();
    let meta = HwpxMeta {
        org: "테스트학교".into(),
        date: "2026-12-11".into(),
        dept: "행정실".into(),
        name: "테스트".into(),
        usage: "교육용".into(),
        account: "교육비특별회계".into(),
        opinion: String::new(),
        unit: String::new(),
        ..Default::default()
    };
    let files = hwpx::generate_hwpx_files(&db, &tpl, &HwpxMode::Disposal, true, &meta).unwrap();
    assert_eq!(files.len(), 1);
    assert!(
        files[0].0.starts_with("불용결정조서_"),
        "파일명: {}",
        files[0].0
    );
    let bytes = &files[0].1;

    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let first_name = zip.by_index(0).unwrap().name().to_string();
    assert_eq!(first_name, "mimetype", "첫 엔트리는 mimetype이어야 함");
    let mut section = String::new();
    zip.by_name("Contents/section0.xml")
        .unwrap()
        .read_to_string(&mut section)
        .unwrap();
    let mut header = String::new();
    zip.by_name("Contents/header.xml")
        .unwrap()
        .read_to_string(&mut header)
        .unwrap();
    let mut hpf = String::new();
    zip.by_name("Contents/content.hpf")
        .unwrap()
        .read_to_string(&mut hpf)
        .unwrap();
    // 불용결정조서 양식: 사진은 들어가지 않는다
    assert!(zip.by_name("BinData/image1.jpg").is_err(), "BinData 이미지가 있으면 안 됨");
    assert_eq!(section.matches("<hp:pic ").count(), 0, "pic 수");
    assert!(!hpf.contains("BinData/"), "manifest에 BinData가 있으면 안 됨");
    assert_eq!(section.matches("<?xml").count(), 1, "XML 선언은 1개여야 함");
    assert!(!section.contains("</hp:tbl>>"), "표 뒤에 stray '>' 문자가 있으면 안 됨");
    // 제목(부서 반영) + 금액단위 문단 보존, 가로 페이지·표 너비 보존
    assert!(section.contains("불용결정조서(행정실)"), "제목 부서 반영 실패");
    assert!(section.contains("(금액단위 : 원)"), "금액단위 문단 없음");
    assert!(section.contains("landscape=\"NARROWLY\""));
    assert!(section.contains("width=\"75077\""), "표 너비가 양식과 달라짐");
    // 표: 헤더 2행(14셀+2셀) + 데이터 1행(15셀) = 3행, 셀 31개
    assert_eq!(section.matches("<hp:tr>").count(), 3, "tr 수");
    assert_eq!(section.matches("<hp:tc ").count(), 31, "tc 수");
    assert_eq!(section.matches("rowCnt=\"3\"").count(), 1, "rowCnt 갱신 실패");
    // 데이터 행 값 매핑
    assert!(section.contains("노후화로 수리 불가"), "불용사유(비고) 없음");
    assert!(section.contains("2026.12.11."), "불용결정일자 없음");
    assert!(section.contains("교육비특별회계"), "회계구분 없음");
    assert!(section.contains("폐기"), "처분의견(폐기) 없음");
    assert!(section.contains(&target.asset_class_no), "분류번호 없음");
    // 헤더 XML은 양식 그대로 (구 사진대장용 테두리 추가 없음)
    assert!(!header.contains("#EDF2F7"), "구 양식 테두리가 섞임");
    assert!(header.contains("borderFill"), "헤더 테두리 없음");

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(Path::new(&format!("{}-wal", db_path.display())));
    let _ = std::fs::remove_file(Path::new(&format!("{}-shm", db_path.display())));
}

#[test]
fn xlsx_export_roundtrip() {
    let Some(xlsx_path) = find_xlsx() else {
        return;
    };
    let db_path = temp_db_path("export");
    let _ = std::fs::remove_file(&db_path);
    let db = Db::open(&db_path).unwrap();
    xlsx::sync_xlsx(&db, &xlsx_path).unwrap();
    let out = std::env::temp_dir().join(format!("school_export_{}.xlsx", std::process::id()));
    let n = school_core::export::export_result_xlsx(&db, &HwpxMode::All, false, &out).unwrap();
    assert!(n > 2000);
    let bytes = std::fs::read(&out).unwrap();
    assert!(bytes.starts_with(b"PK"), "xlsx는 ZIP 이어야 함");
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(Path::new(&format!("{}-wal", db_path.display())));
    let _ = std::fs::remove_file(Path::new(&format!("{}-shm", db_path.display())));
}

#[test]
fn real_example_photos_all_three_auto_match() {
    let Some(xlsx_path) = find_xlsx() else {
        return;
    };
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();
    let photos_dir = root.join("assets").join("example_photo");
    let models_dir = root.join("models");
    let has_det = models_dir.join("pp-ocrv6_medium_det.onnx").exists()
        || models_dir.join("pp-ocrv6_small_det.onnx").exists()
        || models_dir.join("pp-ocrv5_server_det.onnx").exists()
        || models_dir.join("pp-ocrv5_mobile_det.onnx").exists();
    let has_rec = models_dir.join("korean-ppocrv6-small-rec.onnx").exists()
        || models_dir.join("korean_pp-ocrv5_mobile_rec.onnx").exists();
    if !photos_dir.exists() || !has_det || !has_rec {
        return;
    }

    let db_path = temp_db_path("real_photos");
    let _ = std::fs::remove_file(&db_path);
    let db = Db::open(&db_path).unwrap();
    xlsx::sync_xlsx(&db, &xlsx_path).unwrap();

    let engine = school_core::batch::OnnxOcrEngine::new(models_dir);
    assert!(engine.is_available());
    let report = school_core::batch::process_folder(&db, &photos_dir, &engine, |_, _, _| {}).unwrap();
    let has_ex2 = photos_dir.join("ex2").exists();
    if has_ex2 {
        assert_eq!(report.counts.total_files, 5);
        // DB에 교실까지 유일 식별되는 4장(Canon 307, Samsung 105, Epson 303, 캐비닛 302)은 자동 매칭
        assert_eq!(report.counts.auto_matched, 4, "검수잔여: {:?}", report.review);
        assert_eq!(report.counts.photos_attached, 4);
        // ex2 실험대(208 예술특화직업실)는 현재 엑셀에 208호가 없고 동일 56122001-23457416 5개 교실(200/204/205/206/207)이 동점이므로
        // 정확한 품목 56122001-23457416-20201211-1..5 만 상위 5후보(>=0.93)로 추천되어야 한다.
        assert_eq!(report.counts.review_needed, 1);
        let rev = &report.review[0];
        assert!(rev.is_sticker, "실험대도 스티커 사진으로 판별되어야 함");
        assert_eq!(rev.candidates.len(), 5);
        for (no, name, score) in &rev.candidates {
            assert!(
                no.starts_with("56122001-23457416-20201211-"),
                "잘못된 후보 포함: {no} {name} {score}"
            );
            assert!(*score >= 0.93, "후보 점수 미달: {no} {score}");
        }
    } else {
        assert_eq!(report.counts.total_files, 3);
        assert_eq!(report.counts.auto_matched, 3, "검수잔여: {:?}", report.review);
        assert_eq!(report.counts.photos_attached, 3);
        assert_eq!(report.counts.review_needed, 0);
    }

    // DB에 유일 식별되는 실제 사진들이 각각의 정확한 관리번호에 자동 매칭되었는지 확인
    let mut expected_nos = vec![
        "44101501-23234323-20200130-1", // Canon 복사기 (307 전담교사실2)
        "43212105-22431443-20170131-1", // Samsung 레이저프린터 (105 교장실)
        "44101503-24406123-20220303-1", // Epson 다기능복사기 (303 전공2-3)
    ];
    if has_ex2 {
        expected_nos.push("56101530-20855752-20081015-2"); // ex2 캐비닛 (302 음악실)
    }
    for expected_no in expected_nos {
        let photos = db.list_photo_metas(expected_no).unwrap();
        assert_eq!(
            photos.len(),
            1,
            "{expected_no}에 정확히 1장의 사진이 자동 매칭되어야 함"
        );
    }

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(Path::new(&format!("{}-wal", db_path.display())));
    let _ = std::fs::remove_file(Path::new(&format!("{}-shm", db_path.display())));
}
