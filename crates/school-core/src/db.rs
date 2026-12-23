//! SQLite(`school_assets.db`) 접근 계층.
//! plan.md §2.1 스키마 + 구 단일HTML 앱 DB 호환 마이그레이션(컬럼 추가)을 담당한다.
//! `school-server`와 내장 웹 서버가 동일 파일을 사용하며 WAL 모드로 동시 접근을 완화한다.

use crate::error::{CoreError, CoreResult};
use crate::match_engine::{
    choseong_compact, is_choseong_only, matches_query, name_score, normalize, relevance_score,
};
use crate::model::{
    format_location_str, format_room_display, normalize_role, parse_room_parts, room_sort_key,
    Asset, DbStats, NameSuggestion, Photo, PhotoMeta, RelatedAsset, RoomInfo, SearchFilter,
    SearchResult, TeacherStat, STATUS_UNCHECKED,
};
use crate::semantic::{
    bytes_to_embedding, calibrate_e5_cosine, cosine_similarity, default_semantic_engine,
    embedding_to_bytes, thesaurus_score, EMBED_MODEL_TAG,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_DB_NAME: &str = "school_assets.db";

const ASSETS_DDL: &str = "CREATE TABLE IF NOT EXISTS assets(
  asset_manage_no TEXT PRIMARY KEY, asset_class_no TEXT DEFAULT '', item_name TEXT DEFAULT '',
  spec TEXT DEFAULT '', acq_date TEXT DEFAULT '', acq_price INTEGER DEFAULT 0,
  qty INTEGER DEFAULT 1, unit_price INTEGER DEFAULT 0,
  location TEXT DEFAULT '', dept_name TEXT DEFAULT '',
  room_no TEXT DEFAULT '', room_name TEXT DEFAULT '',
  actual_room_no TEXT DEFAULT '', actual_room_name TEXT DEFAULT '',
  orig_status TEXT DEFAULT '', life_years TEXT DEFAULT '',
  status TEXT DEFAULT '미확인', actual_location TEXT DEFAULT '', remark TEXT DEFAULT '',
  updated_at TEXT DEFAULT '', updated_by TEXT DEFAULT '', inspected_at TEXT DEFAULT '')";

const ROOMS_DDL: &str = "CREATE TABLE IF NOT EXISTS rooms(
  room_no TEXT NOT NULL DEFAULT '',
  room_name TEXT NOT NULL DEFAULT '',
  display_name TEXT NOT NULL DEFAULT '',
  PRIMARY KEY(room_no, room_name))";

const PHOTOS_DDL: &str = "CREATE TABLE IF NOT EXISTS asset_photos(
  photo_id INTEGER PRIMARY KEY AUTOINCREMENT, asset_manage_no TEXT NOT NULL,
  photo_role TEXT DEFAULT '', image_blob BLOB, thumb_blob BLOB,
  mime_type TEXT DEFAULT 'image/jpeg', file_size INTEGER DEFAULT 0,
  width INTEGER DEFAULT 0, height INTEGER DEFAULT 0,
  ocr_raw_text TEXT DEFAULT '', match_method TEXT DEFAULT '',
  match_score REAL, captured_at TEXT DEFAULT '', uploaded_by TEXT DEFAULT '',
  FOREIGN KEY(asset_manage_no) REFERENCES assets(asset_manage_no))";

const META_DDL: &str =
    "CREATE TABLE IF NOT EXISTS app_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT DEFAULT '')";

const SYNC_LOGS_DDL: &str = "CREATE TABLE IF NOT EXISTS sync_logs(
  log_id INTEGER PRIMARY KEY AUTOINCREMENT, source_file TEXT DEFAULT '',
  inserted_count INTEGER DEFAULT 0, updated_count INTEGER DEFAULT 0,
  excluded_count INTEGER DEFAULT 0, synced_at TEXT DEFAULT '')";

const SEMANTIC_CACHE_DDL: &str = "CREATE TABLE IF NOT EXISTS semantic_embeddings(
  model_tag TEXT NOT NULL, item_name TEXT NOT NULL, vec BLOB NOT NULL,
  PRIMARY KEY(model_tag, item_name))";

/// 구 DB(단일HTML 앱 백업 .db) 컬럼 마이그레이션: 없는 컬럼만 추가한다.
const MIGRATIONS: &[(&str, &str, &str)] = &[
    // (테이블, 컬럼, "TEXT DEFAULT ''" 류 정의)
    ("assets", "actual_location", "TEXT DEFAULT ''"),
    ("assets", "room_no", "TEXT DEFAULT ''"),
    ("assets", "room_name", "TEXT DEFAULT ''"),
    ("assets", "actual_room_no", "TEXT DEFAULT ''"),
    ("assets", "actual_room_name", "TEXT DEFAULT ''"),
    ("assets", "remark", "TEXT DEFAULT ''"),
    ("assets", "qty", "INTEGER DEFAULT 1"),
    ("assets", "unit_price", "INTEGER DEFAULT 0"),
    ("assets", "orig_status", "TEXT DEFAULT ''"),
    ("assets", "life_years", "TEXT DEFAULT ''"),
    ("assets", "updated_at", "TEXT DEFAULT ''"),
    ("assets", "updated_by", "TEXT DEFAULT ''"),
    ("assets", "inspected_at", "TEXT DEFAULT ''"),
    ("asset_photos", "photo_type", "TEXT DEFAULT ''"),
    ("asset_photos", "thumb_blob", "BLOB"),
    ("asset_photos", "ocr_raw_text", "TEXT DEFAULT ''"),
    ("asset_photos", "match_method", "TEXT DEFAULT ''"),
    ("asset_photos", "match_score", "REAL"),
    ("asset_photos", "width", "INTEGER DEFAULT 0"),
    ("asset_photos", "height", "INTEGER DEFAULT 0"),
    ("asset_photos", "mime_type", "TEXT DEFAULT 'image/jpeg'"),
    ("asset_photos", "file_size", "INTEGER DEFAULT 0"),
    ("asset_photos", "captured_at", "TEXT DEFAULT ''"),
    ("asset_photos", "uploaded_by", "TEXT DEFAULT ''"),
];

/// 품명 연관 추천용 사전 계산 인덱스 엔트리 (distinct 품명 단위).
struct NameIndexEntry {
    item_name: String,
    asset_class_no: String,
    spec: String,
    count: usize,
    example_manage_no: String,
    locations: Vec<String>,
    norm: String,
    choseong: String,
    /// 대표 규격들의 정규화형 (최대 4개)
    spec_norms: Vec<String>,
    /// 선택적 ONNX 의미 임베딩 (L2 정규화 벡터)
    embedding: Option<Vec<f32>>,
}

struct NameIndex {
    entries: Vec<NameIndexEntry>,
    has_onnx: bool,
    data_version: i64,
}

pub struct Db {
    conn: Connection,
    pub path: PathBuf,
    /// 품명 인덱스 캐시. upsert/필드 변경 시 무효화한다. 최초 suggest 때 1회 구축.
    name_index: std::sync::Mutex<Option<std::sync::Arc<NameIndex>>>,
}

/// 검색 속도용 인덱스 (기존 DB에도 열 때 만든다).
const INDEX_DDL: &str = "CREATE INDEX IF NOT EXISTS idx_assets_item_name ON assets(item_name);
CREATE INDEX IF NOT EXISTS idx_assets_class_no ON assets(asset_class_no);
CREATE INDEX IF NOT EXISTS idx_assets_location ON assets(location);
CREATE INDEX IF NOT EXISTS idx_assets_room_no ON assets(room_no);
CREATE INDEX IF NOT EXISTS idx_assets_status ON assets(status);
CREATE INDEX IF NOT EXISTS idx_assets_updated_by ON assets(updated_by);
CREATE INDEX IF NOT EXISTS idx_photos_manage_no ON asset_photos(asset_manage_no);
CREATE INDEX IF NOT EXISTS idx_photos_uploaded_by ON asset_photos(uploaded_by);";

fn now_str() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

impl Db {
    /// DB를 열거나 새로 만든다. WAL + busy_timeout 적용, 스키마 마이그레이션 포함.
    pub fn open(path: &Path) -> CoreResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| CoreError::Db(format!("DB 열기 실패 {}: {e}", path.display())))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(ASSETS_DDL)?;
        conn.execute_batch(ROOMS_DDL)?;
        conn.execute_batch(PHOTOS_DDL)?;
        conn.execute_batch(META_DDL)?;
        conn.execute_batch(SYNC_LOGS_DDL)?;
        conn.execute_batch(SEMANTIC_CACHE_DDL)?;
        // 기존 DB 마이그레이션(컬럼 추가)을 인덱스 생성보다 먼저 실행해야 신규 컬럼 인덱스가 안전하다.
        Self::ensure_columns(&conn)?;
        Self::backfill_rooms(&conn)?;
        conn.execute_batch(INDEX_DDL)?;
        // 구 photo_type -> photo_role 복사 (photo_role 컬럼이 비어있는 행)
        let _ = conn.execute(
            "UPDATE asset_photos SET photo_role = photo_type
             WHERE (photo_role IS NULL OR photo_role = '') AND photo_type IS NOT NULL AND photo_type != ''",
            [],
        );
        Ok(Db {
            conn,
            path: path.to_path_buf(),
            name_index: std::sync::Mutex::new(None),
        })
    }

    /// 인메모리 DB (테스트·임시 조회용)
    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(ASSETS_DDL)?;
        conn.execute_batch(ROOMS_DDL)?;
        conn.execute_batch(PHOTOS_DDL)?;
        conn.execute_batch(META_DDL)?;
        conn.execute_batch(SYNC_LOGS_DDL)?;
        conn.execute_batch(SEMANTIC_CACHE_DDL)?;
        Self::ensure_columns(&conn)?;
        Self::backfill_rooms(&conn)?;
        conn.execute_batch(INDEX_DDL)?;
        Ok(Db {
            conn,
            path: PathBuf::from(":memory:"),
            name_index: std::sync::Mutex::new(None),
        })
    }

    fn ensure_columns(conn: &Connection) -> CoreResult<()> {
        for (table, col, def) in MIGRATIONS {
            let cols = Self::table_columns(conn, table)?;
            if !cols.iter().any(|c| c == col) {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"))?;
            }
        }
        // 신규 photo_role 컬럼이 구 테이블에 없을 수 있음
        let pcols = Self::table_columns(conn, "asset_photos")?;
        if !pcols.iter().any(|c| c == "photo_role") {
            conn.execute_batch("ALTER TABLE asset_photos ADD COLUMN photo_role TEXT DEFAULT ''")?;
        }
        Ok(())
    }

    fn table_columns(conn: &Connection, table: &str) -> CoreResult<Vec<String>> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 기존 DB의 `location` / `actual_location` 문자열을 `(room_no, room_name)`으로 백필하고 `rooms` 테이블을 동기화한다.
    fn backfill_rooms(conn: &Connection) -> CoreResult<()> {
        let mut updates: Vec<(String, String, String, String, String)> = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT asset_manage_no, COALESCE(location,''), COALESCE(actual_location,'')
                 FROM assets
                 WHERE (COALESCE(location,'') != '' AND COALESCE(room_no,'') = '' AND COALESCE(room_name,'') = '')
                    OR (COALESCE(actual_location,'') != '' AND COALESCE(actual_room_no,'') = '' AND COALESCE(actual_room_name,'') = '')",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (no, loc, act) = r?;
                let (rno, rname) = parse_room_parts(&loc);
                let (arno, arname) = parse_room_parts(&act);
                updates.push((no, rno, rname, arno, arname));
            }
        }
        if !updates.is_empty() {
            let tx = conn.unchecked_transaction()?;
            {
                let mut u_stmt = tx.prepare(
                    "UPDATE assets SET room_no = ?1, room_name = ?2, actual_room_no = ?3, actual_room_name = ?4 WHERE asset_manage_no = ?5",
                )?;
                let mut r_stmt = tx.prepare(
                    "INSERT OR REPLACE INTO rooms(room_no, room_name, display_name) VALUES (?1, ?2, ?3)",
                )?;
                for (no, rno, rname, arno, arname) in updates {
                    u_stmt.execute(params![rno, rname, arno, arname, no])?;
                    if !rno.is_empty() || !rname.is_empty() {
                        r_stmt.execute(params![rno, rname, format_room_display(&rno, &rname)])?;
                    }
                    if !arno.is_empty() || !arname.is_empty() {
                        r_stmt.execute(params![arno, arname, format_room_display(&arno, &arname)])?;
                    }
                }
            }
            tx.commit()?;
        }
        // rooms 테이블이 비어 있고 assets에 값이 있다면 재생성
        let room_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM rooms", [], |r| r.get(0))
            .unwrap_or(0);
        if room_cnt == 0 {
            let mut pairs: Vec<(String, String)> = Vec::new();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT COALESCE(room_no,''), COALESCE(room_name,'') FROM assets
                 WHERE COALESCE(room_no,'') != '' OR COALESCE(room_name,'') != ''
                 UNION
                 SELECT DISTINCT COALESCE(actual_room_no,''), COALESCE(actual_room_name,'') FROM assets
                 WHERE COALESCE(actual_room_no,'') != '' OR COALESCE(actual_room_name,'') != ''",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                pairs.push(r?);
            }
            if !pairs.is_empty() {
                let mut r_stmt = conn.prepare(
                    "INSERT OR REPLACE INTO rooms(room_no, room_name, display_name) VALUES (?1, ?2, ?3)",
                )?;
                for (no, name) in pairs {
                    r_stmt.execute(params![no, name, format_room_display(&no, &name)])?;
                }
            }
        }
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    fn invalidate_name_index(&self) {
        if let Ok(mut g) = self.name_index.lock() {
            *g = None;
        }
    }

    /// distinct 품명 단위 인덱스를 구축한다 (최초 suggest 시 1회, 이후 캐시 재사용).
    fn build_name_index(&self) -> CoreResult<std::sync::Arc<NameIndex>> {
        let mut stmt = self.conn.prepare(
            "SELECT item_name, asset_class_no, spec, COALESCE(actual_location,''), location, asset_manage_no \
             FROM assets ORDER BY item_name, asset_class_no, asset_manage_no",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut entries: Vec<NameIndexEntry> = Vec::new();
        let mut by_name: HashMap<String, usize> = HashMap::new();
        for r in rows {
            let (item_name, class_no, spec, actual_loc, loc, manage_no) = r?;
            if item_name.trim().is_empty() {
                continue;
            }
            let place = if !actual_loc.trim().is_empty() {
                format_location_str(&actual_loc)
            } else {
                format_location_str(&loc)
            };
            let idx = *by_name.entry(item_name.clone()).or_insert_with(|| {
                entries.push(NameIndexEntry {
                    norm: normalize(&item_name),
                    choseong: choseong_compact(&item_name),
                    item_name: item_name.clone(),
                    asset_class_no: class_no.clone(),
                    spec: spec.clone(),
                    count: 0,
                    example_manage_no: manage_no.clone(),
                    locations: Vec::new(),
                    spec_norms: Vec::new(),
                    embedding: None,
                });
                entries.len() - 1
            });
            let e = &mut entries[idx];
            e.count += 1;
            if e.spec.is_empty() && !spec.is_empty() {
                e.spec = spec.clone();
            }
            if !place.trim().is_empty()
                && e.locations.len() < 3
                && !e.locations.iter().any(|x| x == &place)
            {
                e.locations.push(place);
            }
            let sn = normalize(&spec);
            if !sn.is_empty() && e.spec_norms.len() < 4 && !e.spec_norms.iter().any(|x| x == &sn) {
                e.spec_norms.push(sn);
            }
        }
        // 선택적 CPU ONNX 의미 임베딩 로드/캐시 (모델이 있을 때만 실행)
        let sem = default_semantic_engine();
        let mut has_onnx = false;
        if sem.is_onnx_available() && !entries.is_empty() {
            let mut cached: HashMap<String, Vec<f32>> = HashMap::new();
            if let Ok(mut cstmt) = self.conn.prepare(
                "SELECT item_name, vec FROM semantic_embeddings WHERE model_tag = ?1",
            ) {
                if let Ok(crows) = cstmt.query_map(params![EMBED_MODEL_TAG], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
                }) {
                    for cr in crows.flatten() {
                        cached.insert(cr.0, bytes_to_embedding(&cr.1));
                    }
                }
            }
            let mut missing_idx: Vec<usize> = Vec::new();
            let mut missing_names: Vec<String> = Vec::new();
            for (i, e) in entries.iter_mut().enumerate() {
                if let Some(v) = cached.remove(&e.item_name) {
                    if !v.is_empty() {
                        e.embedding = Some(v);
                        has_onnx = true;
                    }
                } else {
                    missing_idx.push(i);
                    missing_names.push(e.item_name.clone());
                }
            }
            if !missing_names.is_empty() {
                if let Some(vecs) = sem.embed_passages(&missing_names) {
                    if let Ok(tx) = self.conn.unchecked_transaction() {
                        if let Ok(mut ins) = tx.prepare(
                            "INSERT OR REPLACE INTO semantic_embeddings(model_tag, item_name, vec) VALUES (?1, ?2, ?3)",
                        ) {
                            for (idx, vec) in missing_idx.into_iter().zip(vecs.into_iter()) {
                                let blob = embedding_to_bytes(&vec);
                                let _ = ins.execute(params![
                                    EMBED_MODEL_TAG,
                                    &entries[idx].item_name,
                                    blob
                                ]);
                                entries[idx].embedding = Some(vec);
                                has_onnx = true;
                            }
                        }
                        let _ = tx.commit();
                    }
                }
            }
        }
        let data_version = self.data_version();
        Ok(std::sync::Arc::new(NameIndex {
            entries,
            has_onnx,
            data_version,
        }))
    }

    fn data_version(&self) -> i64 {
        self.conn
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    }

    fn name_index(&self) -> CoreResult<std::sync::Arc<NameIndex>> {
        let cur_ver = self.data_version();
        {
            let g = self.name_index.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ix) = g.as_ref() {
                if ix.data_version == cur_ver {
                    return Ok(ix.clone());
                }
            }
        }
        let ix = self.build_name_index()?;
        let mut g = self.name_index.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(ix.clone());
        Ok(ix)
    }

    /// 품명 연관 추천: 타이핑 중인 쿼리에 대해 관련 품명을 유사도 순으로 반환한다.
    /// 문자 유사도(일치·접두·초성·오타) + 내장 한국어 유의어 사전 + CPU ONNX 의미 임베딩을 결합한다.
    pub fn suggest_names(&self, query: &str, limit: usize) -> CoreResult<Vec<NameSuggestion>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let limit = if limit == 0 { 10 } else { limit.min(30) };
        let q_norm = normalize(q);
        // 숫자·하이픈만이면 품명 추천이 의미 없다 (관리번호 검색으로 본다)
        let choseong_only = is_choseong_only(q);
        let digits_only = q.chars().all(|c| c.is_ascii_digit() || c == '-' || c == ' ');
        if (q_norm.is_empty() && !choseong_only) || digits_only {
            return Ok(Vec::new());
        }
        let ix = self.name_index()?;
        let q_vec = if ix.has_onnx && !choseong_only && q_norm.chars().count() >= 2 {
            default_semantic_engine().embed_query(q)
        } else {
            None
        };

        let mut scored: Vec<(f64, &str, &NameIndexEntry)> = Vec::new();
        for e in &ix.entries {
            let lex = name_score(&q_norm, q, &e.norm, &e.choseong, &e.spec_norms);
            let thes = if !choseong_only {
                thesaurus_score(&q_norm, &e.norm, &e.spec_norms)
            } else {
                0.0
            };
            let onnx = match (&q_vec, &e.embedding) {
                (Some(qv), Some(ev)) => calibrate_e5_cosine(cosine_similarity(qv, ev)),
                _ => 0.0,
            };
            let best = lex.max(thes).max(onnx);
            if best >= 0.42 {
                let reason = if lex >= 0.82 {
                    "일치"
                } else if onnx >= lex && onnx >= thes && onnx >= 0.50 {
                    "의미유사(AI)"
                } else if thes >= lex && thes >= 0.60 {
                    "의미유사"
                } else {
                    "유사표기"
                };
                scored.push((best, reason, e));
            }
        }
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.2.count.cmp(&a.2.count))
                .then(a.2.item_name.cmp(&b.2.item_name))
        });
        scored.truncate(limit);
        Ok(scored
            .into_iter()
            .map(|(s, reason, e)| NameSuggestion {
                item_name: e.item_name.clone(),
                asset_class_no: e.asset_class_no.clone(),
                spec: e.spec.clone(),
                count: e.count,
                example_manage_no: e.example_manage_no.clone(),
                locations: e.locations.clone(),
                score: (s * 1000.0).round() / 1000.0,
                reason: reason.to_string(),
            })
            .collect())
    }

    // ---------- 메타 ----------
    pub fn meta_get(&self, key: &str) -> CoreResult<String> {
        let v = self
            .conn
            .query_row(
                "SELECT meta_value FROM app_meta WHERE meta_key = ?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(v.unwrap_or_default())
    }

    pub fn meta_set(&self, key: &str, value: &str) -> CoreResult<()> {
        self.conn.execute(
            "INSERT INTO app_meta(meta_key, meta_value) VALUES (?1, ?2)
             ON CONFLICT(meta_key) DO UPDATE SET meta_value = excluded.meta_value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---------- 물품 ----------
    fn row_to_asset(row: &rusqlite::Row) -> rusqlite::Result<Asset> {
        Ok(Asset {
            asset_manage_no: row.get(0)?,
            asset_class_no: row.get(1)?,
            item_name: row.get(2)?,
            spec: row.get(3)?,
            acq_date: row.get(4)?,
            acq_price: row.get(5)?,
            qty: row.get(6)?,
            unit_price: row.get(7)?,
            location: row.get(8)?,
            dept_name: row.get(9)?,
            orig_status: row.get(10)?,
            life_years: row.get(11)?,
            status: row.get(12).unwrap_or_else(|_| STATUS_UNCHECKED.to_string()),
            actual_location: row.get(13).unwrap_or_default(),
            remark: row.get(14).unwrap_or_default(),
            updated_at: row.get(15).unwrap_or_default(),
            updated_by: row.get(16).unwrap_or_default(),
            inspected_at: row.get(17).unwrap_or_default(),
            room_no: row.get(18).unwrap_or_default(),
            room_name: row.get(19).unwrap_or_default(),
            actual_room_no: row.get(20).unwrap_or_default(),
            actual_room_name: row.get(21).unwrap_or_default(),
        })
    }

    const ASSET_COLS: &'static str = "asset_manage_no, asset_class_no, item_name, spec, acq_date, acq_price, qty, unit_price, location, dept_name, orig_status, life_years, status, actual_location, remark, updated_at, COALESCE(updated_by,''), COALESCE(inspected_at,''), COALESCE(room_no,''), COALESCE(room_name,''), COALESCE(actual_room_no,''), COALESCE(actual_room_name,'')";

    /// 엑셀 행 upsert: 물품관리번호 기준 신규/갱신. 실사필드(status/actual/remark)와
    /// 사진(asset_photos)은 보존한다(plan.md §2.2 병합 정책).
    /// 반환: (신규, 갱신)
    pub fn upsert_assets(&self, rows: &[Asset]) -> CoreResult<(usize, usize)> {
        let mut inserted = 0usize;
        let mut updated = 0usize;
        let now = now_str();
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO assets(asset_manage_no, asset_class_no, item_name, spec, acq_date, acq_price, qty, unit_price, location, dept_name, orig_status, life_years, status, actual_location, remark, updated_at, room_no, room_name)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'미확인','','',?13,?14,?15)
                 ON CONFLICT(asset_manage_no) DO UPDATE SET
                   asset_class_no = excluded.asset_class_no, item_name = excluded.item_name,
                   spec = excluded.spec, acq_date = excluded.acq_date, acq_price = excluded.acq_price,
                   qty = excluded.qty, unit_price = excluded.unit_price,
                   location = excluded.location, dept_name = excluded.dept_name,
                   room_no = excluded.room_no, room_name = excluded.room_name,
                   orig_status = excluded.orig_status, life_years = excluded.life_years,
                   updated_at = excluded.updated_at",
            )?;
            let mut room_stmt = tx.prepare(
                "INSERT OR REPLACE INTO rooms(room_no, room_name, display_name) VALUES (?1, ?2, ?3)",
            )?;
            // 기존 존재 여부를 먼저 세어 신규/갱신을 구분
            let mut exists_stmt = tx.prepare("SELECT 1 FROM assets WHERE asset_manage_no = ?1")?;
            for a in rows {
                let (rno, rname) = if !a.room_no.trim().is_empty() || !a.room_name.trim().is_empty() {
                    (a.room_no.trim().to_string(), a.room_name.trim().to_string())
                } else {
                    parse_room_parts(&a.location)
                };
                let before: Option<i64> = exists_stmt
                    .query_row(params![a.asset_manage_no], |r| r.get(0))
                    .optional()?;
                stmt.execute(params![
                    a.asset_manage_no,
                    a.asset_class_no,
                    a.item_name,
                    a.spec,
                    a.acq_date,
                    a.acq_price,
                    a.qty,
                    a.unit_price,
                    a.location,
                    a.dept_name,
                    a.orig_status,
                    a.life_years,
                    now,
                    rno,
                    rname,
                ])?;
                if !rno.is_empty() || !rname.is_empty() {
                    room_stmt.execute(params![rno, rname, format_room_display(&rno, &rname)])?;
                }
                if before.is_some() {
                    updated += 1;
                } else {
                    inserted += 1;
                }
            }
        }
        tx.commit()?;
        self.invalidate_name_index();
        Ok((inserted, updated))
    }

    pub fn get_asset(&self, manage_no: &str) -> CoreResult<Option<Asset>> {
        let v = self
            .conn
            .query_row(
                &format!(
                    "SELECT {} FROM assets WHERE asset_manage_no = ?1",
                    Self::ASSET_COLS
                ),
                params![manage_no],
                Self::row_to_asset,
            )
            .optional()?;
        Ok(v)
    }

    pub fn all_assets(&self) -> CoreResult<Vec<Asset>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM assets",
            Self::ASSET_COLS
        ))?;
        let rows = stmt.query_map([], Self::row_to_asset)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.sort_by(|a, b| {
            room_sort_key(&a.room_no, &a.room_name)
                .cmp(&room_sort_key(&b.room_no, &b.room_name))
                .then(a.item_name.cmp(&b.item_name))
                .then(a.asset_class_no.cmp(&b.asset_class_no))
        });
        Ok(out)
    }

    /// 검색: 상태/장소는 SQL, 키워드(초성 포함)는 Rust 필터.
    /// 정확히 일치하는 물품(기존 정렬: 보관장소→품명→목록번호)이 있으면 그것만 반환하고,
    /// 없을 때만 오타·부분 유사 등 연관 물품(relevance ≥ 0.5)을 유사도 순으로 보여준다.
    /// (정확 검색 건수를 바꾸지 않으면서, 오타 검색에서 빈 결과가 되지 않게 한다.
    ///  정확 결과가 있을 때의 연관 품명은 suggest_names 자동완성이 담당한다.)
    /// 쿼리가 빌 때와 초성·숫자 쿼리에서는 연관 확장을 하지 않는다.
    pub fn search(&self, filter: &SearchFilter) -> CoreResult<SearchResult> {
        let mut sql = format!("SELECT {} FROM assets WHERE 1=1", Self::ASSET_COLS);
        let mut binds: Vec<String> = Vec::new();
        if !filter.status.is_empty() {
            sql.push_str(" AND status = ?");
            binds.push(filter.status.clone());
        }
        if !filter.location.is_empty() {
            let loc_q = filter.location.trim();
            let (q_no, q_name) = parse_room_parts(loc_q);
            if !q_no.is_empty() && q_name.is_empty() {
                // 실번호 단독 필터(예: "109") — 해당 실번호의 모든 실명 포함
                sql.push_str(" AND (room_no = ? OR actual_room_no = ? OR location = ? OR actual_location = ?)");
                binds.push(q_no.clone());
                binds.push(q_no);
                binds.push(loc_q.to_string());
                binds.push(loc_q.to_string());
            } else {
                // "109 (보건실)" 또는 "109 보건실" 모두 동일 실로 매칭
                sql.push_str(" AND ((room_no = ? AND room_name = ?) OR (actual_room_no = ? AND actual_room_name = ?) OR location = ? OR actual_location = ?)");
                binds.push(q_no.clone());
                binds.push(q_name.clone());
                binds.push(q_no);
                binds.push(q_name);
                binds.push(loc_q.to_string());
                binds.push(loc_q.to_string());
            }
        }
        let worker_filter = filter.worker.trim();
        if worker_filter == "__unworked__" {
            sql.push_str(
                " AND COALESCE(updated_by,'') = '' \
                  AND status = '미확인' \
                  AND COALESCE(actual_location,'') = '' \
                  AND COALESCE(remark,'') = '' \
                  AND NOT EXISTS (SELECT 1 FROM asset_photos p WHERE p.asset_manage_no = assets.asset_manage_no)",
            );
        } else if !worker_filter.is_empty() {
            sql.push_str(
                " AND (COALESCE(updated_by,'') = ? OR EXISTS (SELECT 1 FROM asset_photos p WHERE p.asset_manage_no = assets.asset_manage_no AND COALESCE(p.uploaded_by,'') = ?))",
            );
            binds.push(worker_filter.to_string());
            binds.push(worker_filter.to_string());
        }
        sql.push_str(" ORDER BY item_name, asset_class_no");
        let mut stmt = self.conn.prepare(&sql)?;
        let params_vec: Vec<&dyn rusqlite::ToSql> =
            binds.iter().map(|b| b as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), Self::row_to_asset)?;
        let mut all = Vec::new();
        for r in rows {
            all.push(r?);
        }
        // 실번호 기준 자연 정렬 (실번호 있는 실 오름차순 → 실명 → 품명 → 목록번호)
        all.sort_by(|a, b| {
            room_sort_key(&a.room_no, &a.room_name)
                .cmp(&room_sort_key(&b.room_no, &b.room_name))
                .then(a.item_name.cmp(&b.item_name))
                .then(a.asset_class_no.cmp(&b.asset_class_no))
        });
        // 보유기간(내용연수) 불용 판정 필터 (선택 시)
        let elig_filter = filter.eligibility.trim();
        if !elig_filter.is_empty() {
            let today = chrono::Local::now().date_naive();
            all.retain(|a| {
                let st = a.disposal_check_on(today).status;
                match elig_filter {
                    "eligible" | "불용가능" => st == crate::model::DisposalEligibility::Eligible,
                    "not_yet" | "불용불가" => st == crate::model::DisposalEligibility::NotYet,
                    "unknown" | "연수미지정" => st == crate::model::DisposalEligibility::Unknown,
                    _ => true,
                }
            });
        }
        let mut exact: Vec<Asset> = Vec::new();
        let mut rest: Vec<Asset> = Vec::new();
        for a in all {
            if matches_query(&a, &filter.query) {
                exact.push(a);
            } else {
                rest.push(a);
            }
        }
        // 의미 유사 / 연관 확장:
        // - 정확 일치 결과가 있을 때도 "책상 -> 탁자" 같은 의미 유사 물품은 `related_rows`로 함께 반환한다.
        // - 정확 일치 결과가 0건이면(예: 오타 "예취미" 또는 DB에 탁자만 있을 때 "책상") `rows` 자체를 연관 물품으로 채운다.
        let q_trim = filter.query.trim();
        let q_norm = normalize(q_trim);
        let semantic_eligible = !q_trim.is_empty()
            && !q_norm.is_empty()
            && !is_choseong_only(q_trim)
            && !q_trim
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == ' ');

        let mut semantic_mode = String::new();
        let mut related_scored: Vec<(f64, String, Asset)> = Vec::new();
        if semantic_eligible && !rest.is_empty() {
            // distinct 품명 단위 ONNX 임베딩 유사도 맵을 먼저 구축(O(distinct 품명))해 빠르고 일관되게 점수화한다.
            let mut onnx_by_name: HashMap<String, f64> = HashMap::new();
            let sem = default_semantic_engine();
            if let Ok(ix) = self.name_index() {
                if ix.has_onnx && q_norm.chars().count() >= 2 {
                    if let Some(qv) = sem.embed_query(q_trim) {
                        semantic_mode = "ONNX 의미임베딩(CPU) + 유의어".to_string();
                        for e in &ix.entries {
                            if let Some(ev) = &e.embedding {
                                let sc = calibrate_e5_cosine(cosine_similarity(&qv, ev));
                                if sc >= 0.50 {
                                    onnx_by_name.insert(e.item_name.clone(), sc);
                                }
                            }
                        }
                    }
                }
            }
            if semantic_mode.is_empty() {
                semantic_mode = "내장 유의어 사전".to_string();
            }

            // 동일 (품명, 규격) 조합의 유의어 점수를 캐시해 O(distinct 품명·규격)으로 줄인다.
            let mut thes_cache: HashMap<(String, String), f64> = HashMap::new();
            for a in rest {
                let lex = if exact.is_empty() {
                    relevance_score(&a, q_trim)
                } else {
                    0.0
                };
                let thes = *thes_cache
                    .entry((a.item_name.clone(), a.spec.clone()))
                    .or_insert_with(|| {
                        let spec_norm = normalize(&a.spec);
                        let specs: Vec<String> = if spec_norm.is_empty() {
                            Vec::new()
                        } else {
                            vec![spec_norm]
                        };
                        thesaurus_score(&q_norm, &normalize(&a.item_name), &specs)
                    });
                let onnx = onnx_by_name.get(&a.item_name).copied().unwrap_or(0.0);
                let best = lex.max(thes).max(onnx);
                let min_thresh = if exact.is_empty() { 0.50 } else { 0.58 };
                if best >= min_thresh {
                    let reason = if onnx >= thes && onnx >= lex && onnx >= 0.50 {
                        "의미유사(AI)"
                    } else if thes >= lex && thes >= 0.58 {
                        "의미유사"
                    } else {
                        "유사표기"
                    };
                    related_scored.push((best, reason.to_string(), a));
                }
            }
            related_scored.sort_by(|x, y| {
                y.0.partial_cmp(&x.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(x.2.location.cmp(&y.2.location))
                    .then(x.2.item_name.cmp(&y.2.item_name))
            });
        }

        let (mut filtered, related_rows): (Vec<Asset>, Vec<RelatedAsset>) = if exact.is_empty() {
            (
                related_scored.into_iter().map(|(_, _, a)| a).collect(),
                Vec::new(),
            )
        } else {
            let rel = if filter.offset == 0 {
                // 동일 품명이 상위 24건을 독점하지 않도록 품명당 최대 5건씩 다양하게 노출한다.
                let mut per_name: HashMap<String, usize> = HashMap::new();
                let mut picked: Vec<RelatedAsset> = Vec::new();
                for (score, reason, asset) in related_scored {
                    let cnt = per_name.entry(asset.item_name.clone()).or_insert(0);
                    if *cnt >= 5 {
                        continue;
                    }
                    *cnt += 1;
                    picked.push(RelatedAsset {
                        asset,
                        score: (score * 1000.0).round() / 1000.0,
                        reason,
                    });
                    if picked.len() >= 24 {
                        break;
                    }
                }
                picked
            } else {
                Vec::new()
            };
            (exact, rel)
        };
        let total = filtered.len();
        let limit = if filter.limit == 0 { 60 } else { filter.limit };
        if filter.offset > 0 {
            filtered = filtered.into_iter().skip(filter.offset).collect();
        }
        filtered.truncate(limit);
        let mut nos: Vec<String> = filtered.iter().map(|a| a.asset_manage_no.clone()).collect();
        let today = chrono::Local::now().date_naive();
        let mut disposal_checks = HashMap::with_capacity(filtered.len() + related_rows.len());
        for a in &filtered {
            disposal_checks.insert(a.asset_manage_no.clone(), a.disposal_check_on(today));
        }
        for r in &related_rows {
            nos.push(r.asset.asset_manage_no.clone());
            disposal_checks.insert(
                r.asset.asset_manage_no.clone(),
                r.asset.disposal_check_on(today),
            );
        }
        let photo_counts = self.photo_counts_for(&nos)?;
        let asset_workers = self.asset_workers_for(&nos)?;
        Ok(SearchResult {
            total,
            rows: filtered,
            photo_counts,
            disposal_checks,
            asset_workers,
            related_rows,
            semantic_mode,
        })
    }

    pub fn update_asset_fields(
        &self,
        manage_no: &str,
        status: Option<&str>,
        actual_location: Option<&str>,
        remark: Option<&str>,
    ) -> CoreResult<usize> {
        self.update_asset_fields_by(manage_no, status, actual_location, remark, "")
    }

    /// 실사 상태·실제장소·비고를 단일 원자적 UPDATE로 반영하고, 교사명이 있으면 `updated_by`·`inspected_at`을 기록한다.
    pub fn update_asset_fields_by(
        &self,
        manage_no: &str,
        status: Option<&str>,
        actual_location: Option<&str>,
        remark: Option<&str>,
        teacher_name: &str,
    ) -> CoreResult<usize> {
        let mut sets: Vec<&str> = Vec::new();
        let mut vals: Vec<String> = Vec::new();
        if let Some(s) = status {
            sets.push("status = ?");
            vals.push(s.to_string());
        }
        if let Some(v) = actual_location {
            let (arno, arname) = parse_room_parts(v);
            sets.push("actual_location = ?");
            vals.push(v.to_string());
            sets.push("actual_room_no = ?");
            vals.push(arno.clone());
            sets.push("actual_room_name = ?");
            vals.push(arname.clone());
            if !arno.is_empty() || !arname.is_empty() {
                let _ = self.conn.execute(
                    "INSERT OR REPLACE INTO rooms(room_no, room_name, display_name) VALUES (?1, ?2, ?3)",
                    params![arno, arname, format_room_display(&arno, &arname)],
                );
            }
        }
        if let Some(v) = remark {
            sets.push("remark = ?");
            vals.push(v.to_string());
        }
        if sets.is_empty() {
            return Ok(0);
        }
        let now = now_str();
        sets.push("updated_at = ?");
        vals.push(now.clone());
        sets.push("inspected_at = ?");
        vals.push(now);
        let teacher = teacher_name.trim();
        if !teacher.is_empty() {
            sets.push("updated_by = ?");
            vals.push(teacher.to_string());
        }
        vals.push(manage_no.to_string());
        let sql = format!("UPDATE assets SET {} WHERE asset_manage_no = ?", sets.join(", "));
        let params_vec: Vec<&dyn rusqlite::ToSql> =
            vals.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let n = self
            .conn
            .execute(&sql, rusqlite::params_from_iter(params_vec.iter()))?;
        if n > 0 && actual_location.is_some() {
            self.invalidate_name_index();
        }
        Ok(n)
    }

    /// 사진이 첨부되어 있으나 아직 '미확인' 상태인 물품 건수를 반환한다 (일괄 전환 전 확인창 표시용).
    pub fn count_photo_unchecked(&self) -> CoreResult<usize> {
        let c: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM assets
             WHERE status = ?1
               AND asset_manage_no IN (SELECT DISTINCT asset_manage_no FROM asset_photos)",
            params![STATUS_UNCHECKED],
            |r| r.get(0),
        )?;
        Ok(c)
    }

    /// 사진이 첨부되어 있으나 아직 '미확인' 상태인 물품을 일괄 '불용대상'으로 전환한다.
    pub fn mark_photo_unchecked_as_disposal(&self) -> CoreResult<usize> {
        let now = now_str();
        let n = self.conn.execute(
            "UPDATE assets SET status = ?1, updated_at = ?2
             WHERE status = ?3
               AND asset_manage_no IN (SELECT DISTINCT asset_manage_no FROM asset_photos)",
            params![crate::model::STATUS_DISPOSAL, now, STATUS_UNCHECKED],
        )?;
        Ok(n)
    }

    /// 정규화된 실 디렉터리(`rooms` 테이블) 목록을 실번호 기준으로 정렬해 반환한다.
    pub fn rooms(&self) -> CoreResult<Vec<RoomInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT room_no, room_name, display_name FROM rooms")?;
        let rows = stmt.query_map([], |r| {
            Ok(RoomInfo {
                room_no: r.get(0)?,
                room_name: r.get(1)?,
                display_name: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.sort_by(|a, b| {
            room_sort_key(&a.room_no, &a.room_name).cmp(&room_sort_key(&b.room_no, &b.room_name))
        });
        Ok(out)
    }

    /// 장소 필터용 목록: 실번호 기준 정렬, 표기 형식은 `실번호 (실명)` (예: `109 (보건실)`).
    pub fn locations(&self) -> CoreResult<Vec<String>> {
        let mut pairs: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(room_no,''), COALESCE(room_name,'') FROM assets
             WHERE COALESCE(room_no,'') != '' OR COALESCE(room_name,'') != ''
             UNION
             SELECT COALESCE(actual_room_no,''), COALESCE(actual_room_name,'') FROM assets
             WHERE COALESCE(actual_room_no,'') != '' OR COALESCE(actual_room_name,'') != ''",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            pairs.insert(r?);
        }
        let mut list: Vec<(String, String)> = pairs.into_iter().collect();
        list.sort_by(|a, b| room_sort_key(&a.0, &a.1).cmp(&room_sort_key(&b.0, &b.1)));
        Ok(list
            .into_iter()
            .map(|(no, name)| format_room_display(&no, &name))
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub fn stats(&self) -> CoreResult<DbStats> {
        let total: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))?;
        let mut by_status: HashMap<String, usize> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT status, COUNT(*) FROM assets GROUP BY status")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?))
            })?;
            for r in rows {
                let (s, c) = r?;
                by_status.insert(s, c);
            }
        }
        let photos: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM asset_photos", [], |r| r.get(0))?;
        let photo_assets: usize = self.conn.query_row(
            "SELECT COUNT(DISTINCT asset_manage_no) FROM asset_photos",
            [],
            |r| r.get(0),
        )?;
        // 오늘 날짜 기준 보유기간(내용연수) 불용 가능 여부 집계
        let today = chrono::Local::now().date_naive();
        let (mut eligible_disposal, mut not_yet_disposal, mut unknown_disposal) = (0usize, 0usize, 0usize);
        {
            let mut stmt = self
                .conn
                .prepare("SELECT acq_date, life_years FROM assets")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                ))
            })?;
            for r in rows {
                let (acq, life) = r?;
                match crate::model::check_disposal_eligibility(&acq, &life, today).status {
                    crate::model::DisposalEligibility::Eligible => eligible_disposal += 1,
                    crate::model::DisposalEligibility::NotYet => not_yet_disposal += 1,
                    crate::model::DisposalEligibility::Unknown => unknown_disposal += 1,
                }
            }
        }
        let mut by_teacher: Vec<TeacherStat> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "WITH w AS (
                    SELECT updated_by AS teacher, asset_manage_no FROM assets WHERE COALESCE(updated_by,'') != ''
                    UNION
                    SELECT uploaded_by AS teacher, asset_manage_no FROM asset_photos WHERE COALESCE(uploaded_by,'') != ''
                 ),
                 pc AS (
                    SELECT uploaded_by AS teacher, COUNT(*) AS cnt FROM asset_photos WHERE COALESCE(uploaded_by,'') != '' GROUP BY uploaded_by
                 )
                 SELECT w.teacher, COUNT(DISTINCT w.asset_manage_no), COALESCE(pc.cnt, 0)
                 FROM w
                 LEFT JOIN pc ON pc.teacher = w.teacher
                 GROUP BY w.teacher
                 ORDER BY COUNT(DISTINCT w.asset_manage_no) DESC, w.teacher ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(TeacherStat {
                    teacher: r.get(0)?,
                    assets_worked: r.get(1)?,
                    photos_uploaded: r.get(2)?,
                })
            })?;
            for r in rows {
                by_teacher.push(r?);
            }
        }
        Ok(DbStats {
            total,
            by_status,
            photos,
            photo_assets,
            eligible_disposal,
            not_yet_disposal,
            unknown_disposal,
            by_teacher,
        })
    }

    /// 장소별 등록/실사완료 집계 (웹 통계용): `(실번호 (실명), 전체, 완료)` — 실번호 기준 자연 정렬.
    pub fn location_stats(&self) -> CoreResult<Vec<(String, usize, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(room_no,''), COALESCE(room_name,''), COUNT(*),
                    SUM(CASE WHEN status != '미확인' THEN 1 ELSE 0 END)
             FROM assets GROUP BY room_no, room_name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, usize>(2)?,
                r.get::<_, i64>(3).unwrap_or(0) as usize,
            ))
        })?;
        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        list.sort_by(|a, b| room_sort_key(&a.0, &a.1).cmp(&room_sort_key(&b.0, &b.1)));
        Ok(list
            .into_iter()
            .map(|(no, name, tot, done)| (format_room_display(&no, &name), tot, done))
            .collect())
    }

    /// 동일 물품에 같은 크기·촬영시각의 사진이 이미 저장되어 있는지 확인 (일괄 재스캔 중복 방지).
    pub fn has_photo_signature(
        &self,
        manage_no: &str,
        file_size: i64,
        captured_at: &str,
    ) -> CoreResult<bool> {
        if file_size <= 0 || captured_at.is_empty() {
            return Ok(false);
        }
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM asset_photos
                 WHERE asset_manage_no = ?1 AND file_size = ?2 AND captured_at = ?3
                 LIMIT 1",
                params![manage_no, file_size, captured_at],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    /// 표준화된 ProcessedImage를 일관된 포맷(EXIF 촬영시각 포함)으로 첨부한다.
    pub fn add_processed_photo(
        &self,
        manage_no: &str,
        role: &str,
        processed: &crate::image_proc::ProcessedImage,
        ocr_raw_text: &str,
        match_method: &str,
        match_score: Option<f64>,
    ) -> CoreResult<i64> {
        let captured = processed
            .exif
            .captured_at
            .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string())
            .unwrap_or_default();
        self.add_photo(
            manage_no,
            role,
            &processed.bytes,
            &processed.thumb_bytes,
            "image/jpeg",
            processed.width as i64,
            processed.height as i64,
            ocr_raw_text,
            match_method,
            match_score,
            &captured,
        )
    }

    // ---------- 사진 ----------
    #[allow(clippy::too_many_arguments)]
    pub fn add_photo(
        &self,
        manage_no: &str,
        role: &str,
        image_blob: &[u8],
        thumb_blob: &[u8],
        mime_type: &str,
        width: i64,
        height: i64,
        ocr_raw_text: &str,
        match_method: &str,
        match_score: Option<f64>,
        captured_at: &str,
    ) -> CoreResult<i64> {
        self.add_photo_by(
            manage_no,
            role,
            image_blob,
            thumb_blob,
            mime_type,
            width,
            height,
            ocr_raw_text,
            match_method,
            match_score,
            captured_at,
            "",
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_photo_by(
        &self,
        manage_no: &str,
        role: &str,
        image_blob: &[u8],
        thumb_blob: &[u8],
        mime_type: &str,
        width: i64,
        height: i64,
        ocr_raw_text: &str,
        match_method: &str,
        match_score: Option<f64>,
        captured_at: &str,
        uploaded_by: &str,
    ) -> CoreResult<i64> {
        let role = normalize_role(role);
        let now = now_str();
        let captured = if captured_at.is_empty() {
            now.as_str()
        } else {
            captured_at
        };
        let teacher = uploaded_by.trim();
        self.conn.execute(
            "INSERT INTO asset_photos(asset_manage_no, photo_role, photo_type, image_blob, thumb_blob, mime_type, file_size, width, height, ocr_raw_text, match_method, match_score, captured_at, uploaded_by)
             VALUES (?1,?2,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                manage_no,
                role,
                image_blob,
                thumb_blob,
                mime_type,
                image_blob.len() as i64,
                width,
                height,
                ocr_raw_text,
                match_method,
                match_score,
                captured,
                teacher
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        if !teacher.is_empty() {
            // 사진만 단독 첨부한 경우에도 최초 작업자·최근 실사시각을 물품 레코드에 반영한다.
            let _ = self.conn.execute(
                "UPDATE assets
                 SET updated_by = CASE WHEN COALESCE(updated_by,'') = '' THEN ?1 ELSE updated_by END,
                     inspected_at = ?2
                 WHERE asset_manage_no = ?3",
                params![teacher, now, manage_no],
            );
        }
        Ok(id)
    }

    fn row_to_photo(row: &rusqlite::Row) -> rusqlite::Result<Photo> {
        Ok(Photo {
            photo_id: row.get(0)?,
            asset_manage_no: row.get(1)?,
            photo_role: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            mime_type: row.get(3)?,
            file_size: row.get(4)?,
            width: row.get(5)?,
            height: row.get(6)?,
            ocr_raw_text: row.get(7).unwrap_or_default(),
            match_method: row.get(8).unwrap_or_default(),
            match_score: row.get(9).ok().flatten(),
            captured_at: row.get(10).unwrap_or_default(),
            uploaded_by: row.get(11).unwrap_or_default(),
            image_blob: row.get(12).unwrap_or_default(),
            thumb_blob: row.get(13).unwrap_or_default(),
        })
    }

    const PHOTO_COLS: &'static str = "photo_id, asset_manage_no,
        CASE WHEN photo_role IS NOT NULL AND photo_role != '' THEN photo_role ELSE COALESCE(photo_type,'') END,
        COALESCE(mime_type,'image/jpeg'), COALESCE(file_size,0), COALESCE(width,0), COALESCE(height,0),
        COALESCE(ocr_raw_text,''), COALESCE(match_method,''), match_score, COALESCE(captured_at,''),
        COALESCE(uploaded_by,''), COALESCE(image_blob, x''), COALESCE(thumb_blob, x'')";

    pub fn list_photos(&self, manage_no: &str) -> CoreResult<Vec<Photo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM asset_photos WHERE asset_manage_no = ?1 ORDER BY photo_id",
            Self::PHOTO_COLS
        ))?;
        let rows = stmt.query_map(params![manage_no], Self::row_to_photo)?;
        let mut out = Vec::new();
        for r in rows {
            let mut p = r?;
            if p.photo_role.is_empty() {
                p.photo_role = crate::model::ROLE_WHOLE.to_string();
            }
            out.push(p);
        }
        Ok(out)
    }

    const PHOTO_META_COLS: &'static str = "photo_id, asset_manage_no,
        CASE WHEN photo_role IS NOT NULL AND photo_role != '' THEN photo_role ELSE COALESCE(photo_type,'') END,
        COALESCE(mime_type,'image/jpeg'), COALESCE(file_size,0), COALESCE(width,0), COALESCE(height,0),
        COALESCE(ocr_raw_text,''), COALESCE(match_method,''), match_score, COALESCE(captured_at,''),
        COALESCE(uploaded_by,'')";

    pub fn list_photo_metas(&self, manage_no: &str) -> CoreResult<Vec<PhotoMeta>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM asset_photos WHERE asset_manage_no = ?1 ORDER BY photo_id",
            Self::PHOTO_META_COLS
        ))?;
        let rows = stmt.query_map(params![manage_no], |row| {
            let mut role = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            if role.is_empty() {
                role = crate::model::ROLE_WHOLE.to_string();
            }
            Ok(PhotoMeta {
                photo_id: row.get(0)?,
                asset_manage_no: row.get(1)?,
                photo_role: role,
                mime_type: row.get(3)?,
                file_size: row.get(4)?,
                width: row.get(5)?,
                height: row.get(6)?,
                ocr_raw_text: row.get(7).unwrap_or_default(),
                match_method: row.get(8).unwrap_or_default(),
                match_score: row.get(9).ok().flatten(),
                captured_at: row.get(10).unwrap_or_default(),
                uploaded_by: row.get(11).unwrap_or_default(),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_photo(&self, photo_id: i64) -> CoreResult<Option<Photo>> {
        let v = self
            .conn
            .query_row(
                &format!("SELECT {} FROM asset_photos WHERE photo_id = ?1", Self::PHOTO_COLS),
                params![photo_id],
                Self::row_to_photo,
            )
            .optional()?;
        Ok(v)
    }

    pub fn delete_photo(&self, photo_id: i64) -> CoreResult<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM asset_photos WHERE photo_id = ?1", params![photo_id])?)
    }

    pub fn photo_counts_for(
        &self,
        nos: &[String],
    ) -> CoreResult<HashMap<String, i64>> {
        let mut map = HashMap::new();
        if nos.is_empty() {
            return Ok(map);
        }
        for chunk in nos.chunks(500) {
            let placeholders: Vec<&str> = chunk.iter().map(|_| "?").collect();
            let sql = format!(
                "SELECT asset_manage_no, COUNT(*) FROM asset_photos WHERE asset_manage_no IN ({}) GROUP BY asset_manage_no",
                placeholders.join(",")
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|n| n as &dyn rusqlite::ToSql).collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for r in rows {
                let (no, c) = r?;
                map.insert(no, c);
            }
        }
        Ok(map)
    }

    /// 여러 물품에 대해 작업을 수행한 교사명 목록을 한 번에 조회한다 (updated_by ∪ asset_photos.uploaded_by).
    pub fn asset_workers_for(
        &self,
        nos: &[String],
    ) -> CoreResult<HashMap<String, Vec<String>>> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        if nos.is_empty() {
            return Ok(map);
        }
        for chunk in nos.chunks(500) {
            let placeholders: Vec<&str> = chunk.iter().map(|_| "?").collect();
            let ph = placeholders.join(",");
            let params_vec: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|n| n as &dyn rusqlite::ToSql).collect();

            let sql_a = format!(
                "SELECT asset_manage_no, COALESCE(updated_by,'') FROM assets WHERE asset_manage_no IN ({ph}) AND COALESCE(updated_by,'') != ''"
            );
            let mut st_a = self.conn.prepare(&sql_a)?;
            let rows_a = st_a.query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in rows_a {
                let (no, who) = r?;
                let entry = map.entry(no).or_default();
                if !entry.contains(&who) {
                    entry.push(who);
                }
            }

            let sql_p = format!(
                "SELECT DISTINCT asset_manage_no, COALESCE(uploaded_by,'') FROM asset_photos WHERE asset_manage_no IN ({ph}) AND COALESCE(uploaded_by,'') != '' ORDER BY photo_id"
            );
            let mut st_p = self.conn.prepare(&sql_p)?;
            let rows_p = st_p.query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in rows_p {
                let (no, who) = r?;
                let entry = map.entry(no).or_default();
                if !entry.contains(&who) {
                    entry.push(who);
                }
            }
        }
        Ok(map)
    }

    pub fn asset_workers(&self, manage_no: &str) -> CoreResult<Vec<String>> {
        let nos = vec![manage_no.to_string()];
        Ok(self.asset_workers_for(&nos)?.remove(manage_no).unwrap_or_default())
    }

    /// 현재 교사(`current_teacher`) 외에 다른 교사(또는 교사명 미기록 기존 작업)가 이미 해당 물품을 작업했는지 판정한다.
    /// 반환: `(other_workers, has_unattributed_work, photo_count)`
    pub fn asset_other_work_info(
        &self,
        asset: &Asset,
        current_teacher: &str,
    ) -> CoreResult<(Vec<String>, bool, i64)> {
        let workers = self.asset_workers(&asset.asset_manage_no)?;
        let cur = current_teacher.trim();
        let other_workers: Vec<String> = workers
            .iter()
            .filter(|w| cur.is_empty() || w.as_str() != cur)
            .cloned()
            .collect();
        let nos = vec![asset.asset_manage_no.clone()];
        let photo_count = self
            .photo_counts_for(&nos)?
            .get(&asset.asset_manage_no)
            .copied()
            .unwrap_or(0);
        let has_unattributed_work = workers.is_empty()
            && (asset.status != STATUS_UNCHECKED
                || photo_count > 0
                || !asset.actual_location.trim().is_empty()
                || !asset.remark.trim().is_empty());
        Ok((other_workers, has_unattributed_work, photo_count))
    }

    // ---------- 동기화 로그 ----------
    pub fn log_sync(
        &self,
        source_file: &str,
        inserted: usize,
        updated: usize,
        excluded: usize,
    ) -> CoreResult<()> {
        self.conn.execute(
            "INSERT INTO sync_logs(source_file, inserted_count, updated_count, excluded_count, synced_at) VALUES (?1,?2,?3,?4,?5)",
            params![source_file, inserted, updated, excluded, now_str()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Asset, ROLE_WHOLE, STATUS_DISPOSAL};

    fn sample(no: &str) -> Asset {
        Asset {
            asset_manage_no: no.into(),
            asset_class_no: "1042".into(),
            item_name: "예취기".into(),
            location: "312 전공2-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn upsert_preserves_inspection_and_photos() {
        let db = Db::open_in_memory().unwrap();
        let (i, u) = db.upsert_assets(&[sample("1042-20240101-1")]).unwrap();
        assert_eq!((i, u), (1, 0));
        db.update_asset_fields(
            "1042-20240101-1",
            Some(STATUS_DISPOSAL),
            Some("창고"),
            Some("노후화"),
        )
        .unwrap();
        let pid = db
            .add_photo(
                "1042-20240101-1",
                ROLE_WHOLE,
                b"jpeg-bytes",
                b"thumb",
                "image/jpeg",
                1280,
                960,
                "",
                "수동첨부",
                None,
                "",
            )
            .unwrap();
        assert!(pid > 0);

        // 재동기화: 품명만 바뀌고 실사 상태·사진은 보존돼야 한다
        let mut changed = sample("1042-20240101-1");
        changed.item_name = "예취기(신형)".into();
        let (i, u) = db.upsert_assets(&[changed]).unwrap();
        assert_eq!((i, u), (0, 1));
        let a = db.get_asset("1042-20240101-1").unwrap().unwrap();
        assert_eq!(a.item_name, "예취기(신형)");
        assert_eq!(a.status, STATUS_DISPOSAL);
        assert_eq!(a.actual_location, "창고");
        assert_eq!(db.list_photos("1042-20240101-1").unwrap().len(), 1);
    }

    #[test]
    fn search_and_stats() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_assets(&[sample("1-1-1"), sample("2-1-1")]).unwrap();
        let res = db
            .search(&SearchFilter {
                query: "ㅇㅊㄱ".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.total, 2);
        let res = db
            .search(&SearchFilter {
                query: "없는물품".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.total, 0);
        assert_eq!(db.stats().unwrap().total, 2);
    }

    #[test]
    fn suggest_and_related_search() {
        let db = Db::open_in_memory().unwrap();
        let mut a1 = sample("1-1-1");
        a1.spec = "예취기 HS-500".into();
        let mut a2 = sample("2-1-1");
        a2.item_name = "전동드릴".into();
        a2.spec = "드릴 DT-100".into();
        db.upsert_assets(&[a1, a2]).unwrap();

        // 접두·초성·오타·규격 쿼리 모두 예취기를 추천한다
        for q in ["예취", "ㅇㅊㄱ", "예취미", "HS-500"] {
            let s = db.suggest_names(q, 10).unwrap();
            assert!(
                s.iter().any(|x| x.item_name == "예취기"),
                "q={q} suggestions={s:?}"
            );
        }
        // 빈 쿼리, 무관한 쿼리
        assert!(db.suggest_names("", 10).unwrap().is_empty());
        assert!(db
            .suggest_names("우주망원경", 10)
            .unwrap()
            .iter()
            .all(|x| x.item_name != "예취기"));

        // 오타 검색: 정확 일치 0건이어도 연관 물품이 목록 뒤에 붙는다
        let res = db
            .search(&SearchFilter {
                query: "예취미".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(res.rows.iter().any(|a| a.item_name == "예취기"), "{res:?}");
        // 정확한 검색 결과 수는 기존과 동일하게 유지된다 (연관 확장으로 늘지 않음)
        let res2 = db
            .search(&SearchFilter {
                query: "예취기".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res2.total, 1); // 예취기는 a1 뿐 (a2는 전동드릴로 교체)
    }

    #[test]
    fn semantic_search_desk_returns_table() {
        let db = Db::open_in_memory().unwrap();
        let mut desk = sample("10-1");
        desk.item_name = "사무용책상".into();
        let mut table = sample("10-2");
        table.item_name = "회의용탁자".into();
        let mut fridge = sample("10-3");
        fridge.item_name = "냉장고".into();
        db.upsert_assets(&[desk, table, fridge]).unwrap();

        // "책상" 검색 시 정확 일치(사무용책상) + 의미 유사(회의용탁자)가 함께 반환된다
        let res = db
            .search(&SearchFilter {
                query: "책상".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.total, 1);
        assert_eq!(res.rows[0].item_name, "사무용책상");
        assert!(
            res.related_rows
                .iter()
                .any(|r| r.asset.item_name == "회의용탁자"),
            "related_rows={:?}",
            res.related_rows
        );
        assert!(
            res.related_rows
                .iter()
                .all(|r| r.asset.item_name != "냉장고"),
            "무관 품목이 포함되면 안 됨"
        );

        // 자동완성 추천에서도 "책상" 입력 시 "회의용탁자"가 함께 뜬다
        let sug = db.suggest_names("책상", 10).unwrap();
        assert!(sug.iter().any(|s| s.item_name == "회의용탁자"), "{sug:?}");
    }

    #[test]
    fn teacher_attribution_migration_and_conflict_detection() {
        // 1) 구 스키마(updated_by/inspected_at/uploaded_by 없음) DB 파일을 Db::open으로 열어도 인덱스 생성이 실패하지 않아야 한다
        let tmp = std::env::temp_dir().join(format!(
            "school_legacy_mig_{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        {
            let raw = Connection::open(&tmp).unwrap();
            raw.execute_batch(
                "CREATE TABLE assets(asset_manage_no TEXT PRIMARY KEY, asset_class_no TEXT DEFAULT '', item_name TEXT DEFAULT '', spec TEXT DEFAULT '', acq_date TEXT DEFAULT '', acq_price INTEGER DEFAULT 0, location TEXT DEFAULT '', dept_name TEXT DEFAULT '', status TEXT DEFAULT '미확인');
                 CREATE TABLE asset_photos(photo_id INTEGER PRIMARY KEY AUTOINCREMENT, asset_manage_no TEXT NOT NULL, photo_type TEXT DEFAULT '', image_blob BLOB);",
            )
            .unwrap();
        }
        let db = Db::open(&tmp).unwrap();
        db.upsert_assets(&[sample("A-1"), sample("A-2")]).unwrap();

        // 2) 교사 김영희가 A-1 상태 변경 + 사진 업로드
        db.update_asset_fields_by("A-1", Some(STATUS_DISPOSAL), None, Some("노후"), "김영희")
            .unwrap();
        db.add_photo_by("A-1", ROLE_WHOLE, b"jpg", b"th", "image/jpeg", 10, 10, "", "수동첨부", None, "", "김영희")
            .unwrap();

        // 엑셀 재동기화 시 updated_by와 inspected_at은 보존되어야 한다
        db.upsert_assets(&[sample("A-1")]).unwrap();
        let a1 = db.get_asset("A-1").unwrap().unwrap();
        assert_eq!(a1.updated_by, "김영희");
        assert!(!a1.inspected_at.is_empty());

        // 3) 박철수 기준 타교사 작업 감지
        let (others, unattr, pcnt) = db.asset_other_work_info(&a1, "박철수").unwrap();
        assert_eq!(others, vec!["김영희".to_string()]);
        assert!(!unattr);
        assert_eq!(pcnt, 1);

        // 김영희 본인 기준에서는 타교사 작업 없음
        let (others_self, _, _) = db.asset_other_work_info(&a1, "김영희").unwrap();
        assert!(others_self.is_empty());

        // 4) 교사별 필터(내 작업 / 미작업) 및 통계 검증
        let r_kim = db
            .search(&SearchFilter {
                worker: "김영희".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r_kim.total, 1);
        assert_eq!(r_kim.rows[0].asset_manage_no, "A-1");
        assert_eq!(r_kim.asset_workers.get("A-1").unwrap(), &vec!["김영희".to_string()]);

        let r_unw = db
            .search(&SearchFilter {
                worker: "__unworked__".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r_unw.total, 1);
        assert_eq!(r_unw.rows[0].asset_manage_no, "A-2");

        let stats = db.stats().unwrap();
        assert_eq!(stats.by_teacher.len(), 1);
        assert_eq!(stats.by_teacher[0].teacher, "김영희");
        assert_eq!(stats.by_teacher[0].assets_worked, 1);
        assert_eq!(stats.by_teacher[0].photos_uploaded, 1);

        drop(db);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(Path::new(&format!("{}-wal", tmp.display())));
        let _ = std::fs::remove_file(Path::new(&format!("{}-shm", tmp.display())));
    }

    #[test]
    fn room_normalization_backfill_sort_and_filter() {
        let db = Db::open_in_memory().unwrap();
        let make = |no: &str, loc: &str| Asset {
            asset_manage_no: no.into(),
            asset_class_no: "1000".into(),
            item_name: "테스트비품".into(),
            location: loc.into(),
            ..Default::default()
        };
        db.upsert_assets(&[
            make("A-1", "복도"),
            make("A-2", "124 체력단련실(고)"),
            make("A-3", "109 보건실"),
            make("A-4", "124 체력단련실"),
            make("A-5", "111-1 판매실습실(전공)"),
        ])
        .unwrap();

        let locs = db.locations().unwrap();
        assert_eq!(
            locs,
            vec![
                "109 (보건실)".to_string(),
                "111-1 (판매실습실(전공))".to_string(),
                "124 (체력단련실)".to_string(),
                "124 (체력단련실(고))".to_string(),
                "복도".to_string(),
            ]
        );
        assert_eq!(db.rooms().unwrap().len(), 5);

        // 실번호 단독 필터("124") -> 같은 번호의 두 실 모두 조회
        let r124 = db
            .search(&SearchFilter {
                location: "124".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r124.total, 2);

        // 표준 표기 필터("109 (보건실)") & 원본 표기 필터("109 보건실") 모두 매칭
        assert_eq!(
            db.search(&SearchFilter {
                location: "109 (보건실)".into(),
                ..Default::default()
            })
            .unwrap()
            .total,
            1
        );
        assert_eq!(
            db.search(&SearchFilter {
                location: "109 보건실".into(),
                ..Default::default()
            })
            .unwrap()
            .total,
            1
        );
        assert_eq!(db.all_assets().unwrap()[0].display_location(), "109 (보건실)");
        assert_eq!(db.location_stats().unwrap()[0].0, "109 (보건실)");
    }
}
