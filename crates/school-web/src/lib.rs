//! 물품 실사 서버 호스트 공용 웹 서버.
//! Slint 서버 앱(`school-server`)이 사용하며,
//! 모바일/반응형 웹 클라이언트(`assets/web.html`)를 임베드해 서빙한다.
//! 카메라 권한(HTTPS)은 Tailscale Serve/Funnel이 제공하는 `*.ts.net` 주소로 충족한다.

pub mod netinfo;

use axum::{
    extract::{ConnectInfo, Multipart, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use school_core::batch::{analyze_image_bytes, default_engine, OcrEngine, PhotoKind};
use school_core::db::Db;
use school_core::export::export_result_xlsx_bytes_filtered;
use school_core::hwpx::{
    collect_rows_filtered, generate_hwpx_files_from_rows, pack_hwpx_zip, HwpxMeta, HwpxMode,
    HWPX_CHUNK,
};
use school_core::image_proc::process_image_bytes;
use school_core::match_engine::AUTO_MATCH_THRESHOLD;
use school_core::model::{
    is_valid_role, is_valid_status, normalize_role, DisposalEligibility, SearchFilter,
    STATUS_DISPOSAL, STATUS_UNCHECKED,
};
use school_core::semantic::default_semantic_engine;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const WEB_HTML: &str = include_str!("../assets/web.html");
/// 기본 불용결정조서 HWPX 양식 (웹에서 별도 양식 파일 업로드 없이도 즉시 생성·다운로드 가능).
pub const DEFAULT_HWPX_TEMPLATE: &[u8] =
    include_bytes!("../../../assets/불용결정조서(직업부).hwpx.hwpx");

/// 관리자 계정 (환경변수 SCHOOL_ADMIN_PASSWORD 로 재정의 가능, 기본값 123admin).
const ADMIN_USERNAME: &str = "admin";
const ADMIN_DEFAULT_PASSWORD: &str = "123admin";

/// PIN/관리자 비밀번호 실패 횟수 제한 (Funnel 외부 공개 시 무차별 대입 방어).
const PIN_FAIL_LIMIT: usize = 10;
const PIN_FAIL_WINDOW: Duration = Duration::from_secs(60);
const MAX_PIN_TRACKED_CLIENTS: usize = 1024;
const MAX_SESSIONS: usize = 512;
const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const SESSION_COOKIE_NAME: &str = "school_session";

#[derive(Clone)]
struct SessionInfo {
    teacher: String,
    is_admin: bool,
    pin_epoch: u64,
    last_seen: Instant,
}

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Db>>,
    /// 빈 문자열이면 미설정(교사명만으로 로그인). 설정 시 PIN + 교사명 요구.
    pub pin: Arc<Mutex<String>>,
    /// PIN 변경 시 증가해 이전 세션을 즉시 무효화한다.
    pin_epoch: Arc<AtomicU64>,
    /// 세션 토큰 충돌 방지용 단조 증가 시퀀스
    token_seq: Arc<AtomicU64>,
    /// 클라이언트별 세션 맵 (ASCII hex 쿠키 토큰 → 교사명·세션 정보, UTF-8 헤더 인코딩 문제 원천 차단)
    sessions: Arc<Mutex<HashMap<String, SessionInfo>>>,
    /// 활동 로그 (Slint UI 폴링용 std 채널, 테스트에서는 None)
    pub log_tx: Option<mpsc::Sender<String>>,
    /// OCR 엔진 이름 캐시 (응답 표시용)
    pub engine_name: Arc<Mutex<String>>,
    /// 의미 검색 엔진 상태 캐시
    pub semantic_name: Arc<Mutex<String>>,
    /// 클라이언트별 PIN 실패 타임스탬프 (무차별 대입 제한)
    pin_fails: Arc<Mutex<HashMap<String, Vec<Instant>>>>,
    /// OCR/일괄 분석 동시 실행 제한 (CPU·메모리 과부하 방지)
    ocr_sem: Arc<tokio::sync::Semaphore>,
    /// 공용 OCR 엔진 (테스트에서 모의 엔진 주입 가능)
    ocr_engine: Arc<dyn OcrEngine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinCheck {
    Ok,
    Unauthorized,
    RateLimited,
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_session_token(seq: u64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::with_capacity(64);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u32(pid);
        h.write_u64(seq);
        h.write_u64(i);
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// 교사명 정규화·검증: 앞뒤 공백 제거, 연속 공백 1칸 축약, 제어문자 차단, 1~20자(유니코드 스칼라).
pub fn normalize_teacher_name(raw: &str) -> Result<String, &'static str> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("교사명에 제어 문자는 사용할 수 없습니다.");
    }
    let cleaned: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = cleaned.chars().count();
    if len == 0 {
        return Err("교사명을 입력하세요.");
    }
    if len > 20 {
        return Err("교사명은 20자 이내로 입력하세요.");
    }
    Ok(cleaned)
}

fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
        || headers.contains_key("tailscale-user-login")
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

/// 소켓 피어 IP 기반으로 레이트리밋 키를 결정한다.
/// 루프백(Tailscale Serve/Funnel 로컬 프록시)에서 들어온 경우에만 Tailscale 사용자 헤더 또는
/// 프록시가 끝에 덧붙인 X-Forwarded-For 마지막 IP를 신뢰한다.
fn client_key(headers: &HeaderMap, peer_ip: Option<IpAddr>) -> String {
    match peer_ip {
        Some(ip) if !ip.is_loopback() => ip.to_string(),
        Some(ip) => {
            if let Some(ts_user) = headers
                .get("tailscale-user-login")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return format!("ts:{ts_user}");
            }
            if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
                if let Some(last) = xff.split(',').next_back().map(str::trim) {
                    if !last.is_empty() {
                        return format!("xff:{last}");
                    }
                }
            }
            ip.to_string()
        }
        None => "local".to_string(),
    }
}

impl AppState {
    pub fn new(db: Db, log_tx: Option<mpsc::Sender<String>>) -> Self {
        let engine: Arc<dyn OcrEngine> = Arc::from(default_engine());
        Self::with_ocr_engine(db, log_tx, engine)
    }

    pub fn with_ocr_engine(
        db: Db,
        log_tx: Option<mpsc::Sender<String>>,
        ocr_engine: Arc<dyn OcrEngine>,
    ) -> Self {
        let eng_label = format!("{} ({})", ocr_engine.name(), ocr_engine.status_note());
        AppState {
            db: Arc::new(Mutex::new(db)),
            pin: Arc::new(Mutex::new(String::new())),
            pin_epoch: Arc::new(AtomicU64::new(1)),
            token_seq: Arc::new(AtomicU64::new(1)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            log_tx,
            engine_name: Arc::new(Mutex::new(eng_label)),
            semantic_name: Arc::new(Mutex::new(
                default_semantic_engine().mode_label().to_string(),
            )),
            pin_fails: Arc::new(Mutex::new(HashMap::new())),
            ocr_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            ocr_engine,
        }
    }
    pub fn log(&self, msg: String) {
        if let Some(tx) = &self.log_tx {
            let _ = tx.send(msg);
        }
    }
    pub fn log_as(&self, teacher: &str, msg: String) {
        if teacher.trim().is_empty() {
            self.log(msg);
        } else {
            self.log(format!("[{}] {}", teacher.trim(), msg));
        }
    }
    pub fn set_pin(&self, pin: &str) {
        *self.pin.lock().unwrap_or_else(|e| e.into_inner()) = pin.trim().to_string();
        self.pin_epoch.fetch_add(1, Ordering::SeqCst);
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
    pub fn has_pin(&self) -> bool {
        !self
            .pin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }
    #[cfg(test)]
    fn create_session(&self, teacher: String) -> String {
        self.create_session_with_role(teacher, false)
    }
    fn create_session_with_role(&self, teacher: String, is_admin: bool) -> String {
        let epoch = self.pin_epoch.load(Ordering::SeqCst);
        let seq = self.token_seq.fetch_add(1, Ordering::SeqCst);
        let tok = generate_session_token(seq);
        let now = Instant::now();
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_SESSIONS {
            map.retain(|_, info| {
                info.pin_epoch == epoch && now.duration_since(info.last_seen) < SESSION_TTL
            });
            if map.len() >= MAX_SESSIONS {
                if let Some(oldest_k) = map
                    .iter()
                    .min_by_key(|(_, v)| v.last_seen)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_k);
                }
            }
        }
        map.insert(
            tok.clone(),
            SessionInfo {
                teacher,
                is_admin,
                pin_epoch: epoch,
                last_seen: now,
            },
        );
        tok
    }
    fn remove_session(&self, headers: &HeaderMap) {
        if let Some(tok) = extract_cookie(headers, SESSION_COOKIE_NAME) {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(tok);
        }
    }
    /// 유효한 세션 쿠키에서 (교사명, 관리자여부)를 조회한다 (없거나 만료·PIN 변경 시 None).
    fn session_info(&self, headers: &HeaderMap) -> Option<(String, bool)> {
        let tok = extract_cookie(headers, SESSION_COOKIE_NAME)?;
        let epoch = self.pin_epoch.load(Ordering::SeqCst);
        let now = Instant::now();
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let valid = map.get(tok).is_some_and(|info| {
            info.pin_epoch == epoch && now.duration_since(info.last_seen) < SESSION_TTL
        });
        if valid {
            if let Some(info) = map.get_mut(tok) {
                info.last_seen = now;
                return Some((info.teacher.clone(), info.is_admin));
            }
        } else {
            map.remove(tok);
        }
        None
    }
    pub fn session_teacher(&self, headers: &HeaderMap) -> Option<String> {
        self.session_info(headers).map(|(t, _)| t)
    }
    pub fn is_admin_session(&self, headers: &HeaderMap) -> bool {
        self.session_info(headers).is_some_and(|(_, adm)| adm)
    }
    fn verify_admin_password(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
        supplied_pw: &str,
    ) -> PinCheck {
        let key = format!("admin:{}", client_key(headers, peer_ip));
        let now = Instant::now();
        if self.is_rate_limited(&key, now) {
            return PinCheck::RateLimited;
        }
        let expected = std::env::var("SCHOOL_ADMIN_PASSWORD")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| ADMIN_DEFAULT_PASSWORD.to_string());
        if constant_time_eq(supplied_pw.trim(), expected.trim()) {
            self.clear_pin_failures(&key);
            PinCheck::Ok
        } else {
            if !supplied_pw.trim().is_empty() {
                self.record_pin_failure(key, now);
            }
            PinCheck::Unauthorized
        }
    }
    fn current_teacher(&self, headers: &HeaderMap) -> String {
        self.session_teacher(headers).unwrap_or_default()
    }
    fn record_pin_failure(&self, key: String, now: Instant) {
        let mut map = self.pin_fails.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_PIN_TRACKED_CLIENTS {
            map.retain(|_, times| {
                times.retain(|t| now.duration_since(*t) < PIN_FAIL_WINDOW);
                !times.is_empty()
            });
            if map.len() >= MAX_PIN_TRACKED_CLIENTS {
                map.clear();
            }
        }
        let entry = map.entry(key).or_default();
        entry.retain(|t| now.duration_since(*t) < PIN_FAIL_WINDOW);
        entry.push(now);
    }
    fn is_rate_limited(&self, key: &str, now: Instant) -> bool {
        let mut map = self.pin_fails.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(times) = map.get_mut(key) {
            times.retain(|t| now.duration_since(*t) < PIN_FAIL_WINDOW);
            if times.len() >= PIN_FAIL_LIMIT {
                return true;
            }
        }
        false
    }
    fn clear_pin_failures(&self, key: &str) {
        let mut map = self.pin_fails.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
    }

    pub fn verify_pin_credential(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
        supplied_pin: &str,
    ) -> PinCheck {
        let expected = self.pin.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if expected.is_empty() {
            return PinCheck::Ok;
        }
        let key = client_key(headers, peer_ip);
        let now = Instant::now();
        if self.is_rate_limited(&key, now) {
            return PinCheck::RateLimited;
        }
        if constant_time_eq(supplied_pin.trim(), &expected) {
            self.clear_pin_failures(&key);
            PinCheck::Ok
        } else {
            if !supplied_pin.trim().is_empty() {
                self.record_pin_failure(key, now);
            }
            PinCheck::Unauthorized
        }
    }

    pub fn check_pin(
        &self,
        headers: &HeaderMap,
        query: &HashMap<String, String>,
        peer_ip: Option<IpAddr>,
    ) -> PinCheck {
        let expected = self.pin.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if expected.is_empty() {
            return PinCheck::Ok;
        }
        // 1) HttpOnly 세션 쿠키 확인 (브라우저/이미지 태그 인증)
        if self.session_teacher(headers).is_some() {
            return PinCheck::Ok;
        }
        // 2) X-Pin 헤더(API) 또는 레거시 ?pin= 쿼리 확인
        let key = client_key(headers, peer_ip);
        let now = Instant::now();
        if self.is_rate_limited(&key, now) {
            return PinCheck::RateLimited;
        }
        let from_header = headers
            .get("x-pin")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let from_query = query.get("pin").map(|s| s.as_str()).unwrap_or("");
        let ok = constant_time_eq(from_header, &expected) || constant_time_eq(from_query, &expected);
        if ok {
            self.clear_pin_failures(&key);
            PinCheck::Ok
        } else {
            if !from_header.is_empty() || !from_query.is_empty() {
                self.record_pin_failure(key, now);
            }
            PinCheck::Unauthorized
        }
    }
}

#[derive(Serialize)]
struct ApiError {
    error: String,
}
fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ApiError { error: msg.into() })).into_response()
}
fn pin_reject(check: PinCheck) -> Response {
    match check {
        PinCheck::RateLimited => err(
            StatusCode::TOO_MANY_REQUESTS,
            "PIN 입력 오류가 너무 많습니다. 1분 후 다시 시도하세요.",
        ),
        _ => err(StatusCode::UNAUTHORIZED, "PIN이 필요합니다."),
    }
}

fn safe_image_mime(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        _ => "image/jpeg",
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/auth", post(auth_login))
        .route("/api/logout", post(auth_logout))
        .route("/api/health", get(health))
        .route("/api/stats", get(stats))
        .route("/api/locations", get(locations))
        .route("/api/assets", get(list_assets))
        .route("/api/suggest", get(suggest_names))
        .route("/api/assets/{no}", get(get_asset).patch(patch_asset))
        .route("/api/assets/{no}/photos", post(upload_photo))
        .route("/api/photos/{id}", get(get_photo).delete(delete_photo))
        .route("/api/ocr", post(ocr))
        .route("/api/batch/analyze", post(batch_analyze))
        .route("/api/export/meta", get(export_meta))
        .route("/api/export/candidates", post(export_candidates))
        .route("/api/export/hwpx", post(export_hwpx))
        .route("/api/export/xlsx", post(export_xlsx))
        .route("/api/admin/bulk-mark-disposal", post(admin_bulk_mark_disposal))
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(state)
}

async fn index() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        WEB_HTML,
    )
        .into_response()
}

#[derive(Deserialize)]
struct AuthBody {
    #[serde(default)]
    pin: String,
    #[serde(default)]
    teacher: String,
    #[serde(default)]
    password: String,
}

async fn auth_login(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<AuthBody>,
) -> Response {
    let chk = st.verify_pin_credential(&headers, Some(peer.ip()), &body.pin);
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let raw_teacher = body.teacher.trim();
    let is_admin = raw_teacher.eq_ignore_ascii_case(ADMIN_USERNAME);
    let teacher = if is_admin {
        let pw_chk = st.verify_admin_password(&headers, Some(peer.ip()), &body.password);
        match pw_chk {
            PinCheck::Ok => ADMIN_USERNAME.to_string(),
            PinCheck::RateLimited => {
                return err(
                    StatusCode::TOO_MANY_REQUESTS,
                    "관리자 비밀번호 입력 오류가 너무 많습니다. 1분 후 다시 시도하세요.",
                );
            }
            PinCheck::Unauthorized => {
                return err(
                    StatusCode::UNAUTHORIZED,
                    "관리자(admin) 비밀번호가 올바르지 않습니다.",
                );
            }
        }
    } else if raw_teacher.is_empty() {
        if !st.has_pin() {
            return err(StatusCode::BAD_REQUEST, "교사명을 입력하세요.");
        }
        String::new()
    } else {
        match normalize_teacher_name(raw_teacher) {
            Ok(name) => name,
            Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
        }
    };
    let tok = st.create_session_with_role(teacher.clone(), is_admin);
    let cookie = if is_https_request(&headers) {
        format!("{SESSION_COOKIE_NAME}={tok}; Path=/; HttpOnly; SameSite=Strict; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}={tok}; Path=/; HttpOnly; SameSite=Strict")
    };
    if is_admin {
        st.log("[관리자접속] admin 로그인".to_string());
    } else if !teacher.is_empty() {
        st.log(format!("[접속] {teacher} 선생님 로그인"));
    }
    let mut resp = Json(serde_json::json!({
        "ok": true,
        "teacher": teacher,
        "is_admin": is_admin
    }))
    .into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

async fn auth_logout(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let prev = st.current_teacher(&headers);
    st.remove_session(&headers);
    if !prev.is_empty() {
        st.log(format!("[로그아웃] {prev}"));
    }
    let cookie = if is_https_request(&headers) {
        format!("{SESSION_COOKIE_NAME}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict")
    };
    let mut resp = Json(serde_json::json!({"ok": true})).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

#[derive(Serialize)]
struct Health {
    ok: bool,
    pin_required: bool,
    authenticated: bool,
    teacher: String,
    is_admin: bool,
    db: String,
    total: usize,
    unchecked: usize,
    photos: usize,
    eligible_disposal: usize,
    not_yet_disposal: usize,
    engine: String,
    semantic_engine: String,
}

async fn health(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let pin_required = st.has_pin();
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk == PinCheck::RateLimited {
        return pin_reject(chk);
    }
    if pin_required && chk != PinCheck::Ok {
        return Json(Health {
            ok: true,
            pin_required: true,
            authenticated: false,
            teacher: String::new(),
            is_admin: false,
            db: String::new(),
            total: 0,
            unchecked: 0,
            photos: 0,
            eligible_disposal: 0,
            not_yet_disposal: 0,
            engine: String::new(),
            semantic_engine: String::new(),
        })
        .into_response();
    }
    let (teacher, is_admin) = st.session_info(&headers).unwrap_or_else(|| (String::new(), false));
    let db_arc = st.db.clone();
    let stats_res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        let s = db.stats()?;
        let unchecked = s.by_status.get(STATUS_UNCHECKED).copied().unwrap_or(0);
        let db_name = db
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        Ok::<_, school_core::CoreError>((
            s.total,
            unchecked,
            s.photos,
            s.eligible_disposal,
            s.not_yet_disposal,
            db_name,
        ))
    })
    .await;
    let (total, unchecked, photos, eligible_disposal, not_yet_disposal, db_name) = match stats_res {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("DB 조회 실패: {e}")),
    };
    Json(Health {
        ok: true,
        pin_required,
        authenticated: true,
        teacher,
        is_admin,
        db: db_name,
        total,
        unchecked,
        photos,
        eligible_disposal,
        not_yet_disposal,
        engine: st
            .engine_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        semantic_engine: st
            .semantic_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    })
    .into_response()
}

async fn stats(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.stats()
    })
    .await;
    match res {
        Ok(Ok(s)) => Json(s).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("통계 조회 실패: {e}")),
    }
}

async fn locations(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.locations()
    })
    .await;
    match res {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("장소 조회 실패: {e}")),
    }
}

async fn list_assets(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let raw_limit = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(60usize);
    let filter = SearchFilter {
        query: q.get("q").cloned().unwrap_or_default(),
        status: q.get("status").cloned().unwrap_or_default(),
        location: q.get("loc").cloned().unwrap_or_default(),
        eligibility: q.get("elig").cloned().unwrap_or_default(),
        worker: q.get("worker").cloned().unwrap_or_default(),
        limit: raw_limit.clamp(1, 200),
        offset: q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0),
    };
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.search(&filter)
    })
    .await;
    match res {
        Ok(Ok(r)) => Json(r).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("검색 실패: {e}")),
    }
}

#[derive(Serialize)]
struct SuggestResponse {
    query: String,
    suggestions: Vec<school_core::model::NameSuggestion>,
}

/// 품명 연관 추천 (타이핑 중 자동완성용, 디바운스 호출 전제).
async fn suggest_names(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let query = q.get("q").cloned().unwrap_or_default();
    let limit: usize = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(8usize)
        .clamp(1, 30);
    let db_arc = st.db.clone();
    let q_clone = query.clone();
    let res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.suggest_names(&q_clone, limit)
    })
    .await;
    match res {
        Ok(Ok(suggestions)) => Json(SuggestResponse { query, suggestions }).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("추천 실패: {e}")),
    }
}

#[derive(Serialize)]
struct AssetDetail {
    asset: school_core::model::Asset,
    disposal_check: school_core::model::DisposalCheck,
    photos: Vec<school_core::model::PhotoMeta>,
    workers: Vec<String>,
    other_workers: Vec<String>,
    has_unattributed_work: bool,
}

async fn get_asset(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(no): Path<String>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let teacher = st.current_teacher(&headers);
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || -> school_core::CoreResult<Option<AssetDetail>> {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        match db.get_asset(&no)? {
            Some(asset) => {
                let disposal_check = asset.disposal_check();
                let photos = db.list_photo_metas(&no)?;
                let workers = db.asset_workers(&no)?;
                let (other_workers, has_unattributed_work, _) =
                    db.asset_other_work_info(&asset, &teacher)?;
                Ok(Some(AssetDetail {
                    asset,
                    disposal_check,
                    photos,
                    workers,
                    other_workers,
                    has_unattributed_work,
                }))
            }
            None => Ok(None),
        }
    })
    .await;
    match res {
        Ok(Ok(Some(detail))) => Json(detail).into_response(),
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, "물품을 찾을 수 없습니다."),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("상세 조회 실패: {e}")),
    }
}

#[derive(Deserialize)]
struct PatchBody {
    status: Option<String>,
    actual_location: Option<String>,
    remark: Option<String>,
    #[serde(default)]
    expected_updated_at: Option<String>,
    #[serde(default)]
    force: Option<bool>,
}

enum PatchOutcome {
    NotFound,
    Conflict {
        conflict_teacher: String,
        asset: school_core::model::Asset,
    },
    Updated(school_core::model::Asset),
}

async fn patch_asset(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(no): Path<String>,
    Json(body): Json<PatchBody>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    if let Some(ref s) = body.status {
        if !is_valid_status(s) {
            return err(
                StatusCode::BAD_REQUEST,
                format!("허용되지 않은 실사 상태입니다: {s}"),
            );
        }
    }
    let teacher = st.current_teacher(&headers);
    let teacher_work = teacher.clone();
    let db_arc = st.db.clone();
    let no_clone = no.clone();
    let status_log = body.status.clone().unwrap_or_default();
    let res = tokio::task::spawn_blocking(move || -> school_core::CoreResult<PatchOutcome> {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = db.get_asset(&no_clone)? else {
            return Ok(PatchOutcome::NotFound);
        };
        let force = body.force.unwrap_or(false);
        if !force {
            if let Some(ref exp) = body.expected_updated_at {
                if !exp.is_empty()
                    && existing.updated_at != *exp
                    && !existing.updated_by.is_empty()
                    && existing.updated_by != teacher_work
                {
                    return Ok(PatchOutcome::Conflict {
                        conflict_teacher: existing.updated_by.clone(),
                        asset: existing,
                    });
                }
            }
        }
        db.update_asset_fields_by(
            &no_clone,
            body.status.as_deref(),
            body.actual_location.as_deref(),
            body.remark.as_deref(),
            &teacher_work,
        )?;
        let fresh = db.get_asset(&no_clone)?.unwrap_or(existing);
        Ok(PatchOutcome::Updated(fresh))
    })
    .await;
    match res {
        Ok(Ok(PatchOutcome::Updated(fresh))) => {
            st.log_as(&teacher, format!("[상태변경] {no} {status_log}"));
            Json(serde_json::json!({
                "ok": true,
                "updated_at": fresh.updated_at,
                "updated_by": fresh.updated_by,
                "inspected_at": fresh.inspected_at
            }))
            .into_response()
        }
        Ok(Ok(PatchOutcome::Conflict {
            conflict_teacher,
            asset,
        })) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!("방금 {conflict_teacher} 선생님이 이 물품을 수정했습니다."),
                "conflict_teacher": conflict_teacher,
                "asset": asset
            })),
        )
            .into_response(),
        Ok(Ok(PatchOutcome::NotFound)) => err(StatusCode::NOT_FOUND, "물품을 찾을 수 없습니다."),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("상태 변경 실패: {e}")),
    }
}

async fn upload_photo(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(no): Path<String>,
    mut multipart: Multipart,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    // 먼저 대상 물품 존재 여부 확인 (없는 물품에 불필요한 이미지 디코딩 방지)
    {
        let db_arc = st.db.clone();
        let no_check = no.clone();
        let exists = tokio::task::spawn_blocking(move || {
            let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
            db.get_asset(&no_check).map(|o| o.is_some())
        })
        .await;
        match exists {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return err(StatusCode::NOT_FOUND, "물품을 찾을 수 없습니다."),
            Ok(Err(e)) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("물품 확인 실패: {e}")),
        }
    }
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut role = "물품전체".to_string();
    let mut status: Option<String> = None;
    let mut actual_location: Option<String> = None;
    let mut remark: Option<String> = None;
    let mut ocr_text = String::new();
    let mut client_captured_at = String::new();
    let mut custom_method: Option<String> = None;
    let mut custom_score: Option<f64> = None;
    let mut dedup = false;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    format!("업로드 요청 파싱 실패: {e}"),
                );
            }
        };
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "image" => {
                image_bytes = Some(match field.bytes().await {
                    Ok(b) => b.to_vec(),
                    Err(e) => return err(StatusCode::BAD_REQUEST, format!("업로드 읽기 실패: {e}")),
                });
            }
            "role" => {
                match field.text().await {
                    Ok(t) => role = t,
                    Err(e) => return err(StatusCode::BAD_REQUEST, format!("role 읽기 실패: {e}")),
                }
            }
            "status" => {
                match field.text().await {
                    Ok(t) if !t.trim().is_empty() => status = Some(t),
                    Ok(_) => {}
                    Err(e) => return err(StatusCode::BAD_REQUEST, format!("status 읽기 실패: {e}")),
                }
            }
            "actual_location" => {
                if let Ok(t) = field.text().await {
                    actual_location = Some(t);
                }
            }
            "remark" => {
                if let Ok(t) = field.text().await {
                    remark = Some(t);
                }
            }
            "ocr_text" => {
                if let Ok(t) = field.text().await {
                    ocr_text = t;
                }
            }
            "captured_at" => {
                if let Ok(t) = field.text().await {
                    client_captured_at = t.trim().chars().take(32).collect();
                }
            }
            "match_method" => {
                if let Ok(t) = field.text().await {
                    let s: String = t.trim().chars().take(24).collect();
                    if !s.is_empty() {
                        custom_method = Some(s);
                    }
                }
            }
            "match_score" => {
                if let Ok(t) = field.text().await {
                    if let Ok(v) = t.trim().parse::<f64>() {
                        if v.is_finite() {
                            custom_score = Some(v.clamp(0.0, 1.0));
                        }
                    }
                }
            }
            "dedup" => {
                if let Ok(t) = field.text().await {
                    dedup = matches!(t.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
            }
            _ => {}
        }
    }
    if !is_valid_role(&role) {
        return err(
            StatusCode::BAD_REQUEST,
            format!("허용되지 않은 사진 구분입니다: {role}"),
        );
    }
    if let Some(ref s) = status {
        if !is_valid_status(s) {
            return err(
                StatusCode::BAD_REQUEST,
                format!("허용되지 않은 실사 상태입니다: {s}"),
            );
        }
    }
    let norm_role = normalize_role(&role);
    let Some(bytes) = image_bytes else {
        return err(StatusCode::BAD_REQUEST, "image 필드가 없습니다.");
    };
    let processed = match tokio::task::spawn_blocking(move || process_image_bytes(&bytes)).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("이미지 처리 실패: {e}")),
    };
    let method = custom_method.unwrap_or_else(|| {
        if ocr_text.trim().is_empty() {
            "수동첨부".to_string()
        } else {
            "실시간OCR".to_string()
        }
    });
    let captured = processed
        .exif
        .captured_at
        .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(client_captured_at);
    let img_kb = processed.bytes.len() / 1024;
    let width = processed.width;
    let height = processed.height;
    let teacher = st.current_teacher(&headers);
    let teacher_write = teacher.clone();
    let db_arc = st.db.clone();
    let no_write = no.clone();
    let role_write = norm_role.clone();
    let write_res = tokio::task::spawn_blocking(move || -> school_core::CoreResult<(i64, bool)> {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        if dedup
            && !captured.is_empty()
            && db.has_photo_signature(&no_write, processed.bytes.len() as i64, &captured)?
        {
            return Ok((0, true));
        }
        let id = db.add_photo_by(
            &no_write,
            &role_write,
            &processed.bytes,
            &processed.thumb_bytes,
            "image/jpeg",
            processed.width as i64,
            processed.height as i64,
            &ocr_text,
            &method,
            custom_score,
            &captured,
            &teacher_write,
        )?;
        if status.is_some() || actual_location.is_some() || remark.is_some() {
            db.update_asset_fields_by(
                &no_write,
                status.as_deref(),
                actual_location.as_deref(),
                remark.as_deref(),
                &teacher_write,
            )?;
        }
        Ok((id, false))
    })
    .await;
    let (photo_id, duplicate) = match write_res {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("사진 저장 실패: {e}")),
    };
    if duplicate {
        st.log_as(&teacher, format!("[중복건너뜀] {no} ({norm_role})"));
    } else {
        st.log_as(
            &teacher,
            format!("[사진첨부] {no} ({norm_role}, #{photo_id}) {img_kb}KB"),
        );
    }
    Json(serde_json::json!({
        "ok": true,
        "photo_id": photo_id,
        "duplicate": duplicate,
        "width": width,
        "height": height,
        "uploaded_by": teacher
    }))
    .into_response()
}

async fn get_photo(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<i64>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let thumb = q.get("thumb").map(|v| v == "1").unwrap_or(false);
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.get_photo(id)
    })
    .await;
    match res {
        Ok(Ok(Some(p))) => {
            let bytes = if thumb && !p.thumb_blob.is_empty() {
                p.thumb_blob
            } else {
                p.image_blob
            };
            let mime = safe_image_mime(&p.mime_type);
            (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::CACHE_CONTROL, "private, max-age=300"),
                ],
                bytes,
            )
                .into_response()
        }
        Ok(Ok(None)) => err(StatusCode::NOT_FOUND, "사진이 없습니다."),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("사진 조회 실패: {e}")),
    }
}

async fn delete_photo(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<i64>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let teacher = st.current_teacher(&headers);
    let db_arc = st.db.clone();
    let deleted = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.delete_photo(id)
    })
    .await;
    match deleted {
        Ok(Ok(0)) => err(StatusCode::NOT_FOUND, "삭제할 사진이 없습니다."),
        Ok(Ok(_)) => {
            st.log_as(&teacher, format!("[사진삭제] #{id}"));
            Json(serde_json::json!({"ok": true, "deleted": id})).into_response()
        }
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("사진 삭제 실패: {e}")),
    }
}

#[derive(Serialize)]
struct Candidate {
    asset: school_core::model::Asset,
    disposal_check: school_core::model::DisposalCheck,
    score: f64,
    photo_count: i64,
    workers: Vec<String>,
    other_workers: Vec<String>,
    has_unattributed_work: bool,
}
#[derive(Serialize)]
struct OcrResponse {
    text: String,
    candidates: Vec<Candidate>,
    engine: String,
    is_sticker: bool,
    suggested_role: String,
    reason: String,
    auto_match_no: Option<String>,
    used_rotation_deg: u16,
    used_roi_crop: bool,
}

#[derive(Serialize)]
struct ParsedSummary {
    class_nos: Vec<String>,
    acq_dates: Vec<String>,
    room_numbers: Vec<String>,
    prices: Vec<i64>,
    model_tokens: Vec<String>,
}

#[derive(Serialize)]
struct AutoAttachedInfo {
    photo_id: i64,
    duplicate: bool,
    role: String,
    score: f64,
    uploaded_by: String,
    asset: school_core::model::Asset,
    disposal_check: school_core::model::DisposalCheck,
}

#[derive(Serialize)]
struct BatchAnalyzeResponse {
    outcome: &'static str,
    file_name: String,
    is_sticker: bool,
    photo_kind: &'static str,
    suggested_role: String,
    reason: String,
    ocr_text: String,
    parsed: ParsedSummary,
    used_rotation_deg: u16,
    used_roi_crop: bool,
    top_score: f64,
    captured_at: String,
    engine: String,
    conflict_workers: Vec<String>,
    auto_attached: Option<AutoAttachedInfo>,
    candidates: Vec<Candidate>,
}

fn build_enriched_candidates(
    db: &Db,
    raw: Vec<(school_core::model::Asset, f64)>,
    current_teacher: &str,
) -> Result<Vec<Candidate>, (StatusCode, String)> {
    let nos: Vec<String> = raw.iter().map(|(a, _)| a.asset_manage_no.clone()).collect();
    let photo_counts = db
        .photo_counts_for(&nos)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let workers_map = db
        .asset_workers_for(&nos)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let cur = current_teacher.trim();
    Ok(raw
        .into_iter()
        .map(|(asset, score)| {
            let disposal_check = asset.disposal_check();
            let photo_count = photo_counts
                .get(&asset.asset_manage_no)
                .copied()
                .unwrap_or(0);
            let workers = workers_map
                .get(&asset.asset_manage_no)
                .cloned()
                .unwrap_or_default();
            let other_workers: Vec<String> = workers
                .iter()
                .filter(|w| cur.is_empty() || w.as_str() != cur)
                .cloned()
                .collect();
            let has_unattributed_work = workers.is_empty()
                && (asset.status != STATUS_UNCHECKED
                    || photo_count > 0
                    || !asset.actual_location.trim().is_empty()
                    || !asset.remark.trim().is_empty());
            Candidate {
                asset,
                disposal_check,
                score,
                photo_count,
                workers,
                other_workers,
                has_unattributed_work,
            }
        })
        .collect())
}

fn photo_kind_str(kind: PhotoKind) -> &'static str {
    match kind {
        PhotoKind::Sticker => "sticker",
        PhotoKind::Damage => "damage",
        PhotoKind::Whole => "whole",
        PhotoKind::Unknown => "unknown",
    }
}

async fn ocr(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut file_name = "capture.jpg".to_string();
    let mut active_loc: Option<String> = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return err(StatusCode::BAD_REQUEST, format!("업로드 파싱 실패: {e}"));
            }
        };
        match field.name() {
            Some("image") => {
                if let Some(fnm) = field.file_name() {
                    if !fnm.trim().is_empty() {
                        file_name = fnm.to_string();
                    }
                }
                image_bytes = Some(match field.bytes().await {
                    Ok(b) => b.to_vec(),
                    Err(e) => return err(StatusCode::BAD_REQUEST, format!("이미지 읽기 실패: {e}")),
                });
            }
            Some("loc") => {
                if let Ok(t) = field.text().await {
                    if !t.trim().is_empty() {
                        active_loc = Some(t);
                    }
                }
            }
            _ => {}
        }
    }
    let Some(bytes) = image_bytes else {
        return err(StatusCode::BAD_REQUEST, "image 필드가 없습니다.");
    };
    let teacher = st.current_teacher(&headers);
    let teacher_work = teacher.clone();
    let permit = match st.ocr_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => return err(StatusCode::SERVICE_UNAVAILABLE, "OCR 작업 큐가 닫혔습니다."),
    };
    let engine = st.ocr_engine.clone();
    let db_arc = st.db.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<OcrResponse, (StatusCode, String)> {
        // 클라이언트 연결 끊김/취소 시에도 ONNX 블로킹 작업이 실제 종료될 때까지 세마포어 슬롯 유지
        let _permit = permit;
        let assets = {
            let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
            db.all_assets()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        };
        let analyzed = analyze_image_bytes(
            &bytes,
            &file_name,
            engine.as_ref(),
            &assets,
            active_loc.as_deref(),
            AUTO_MATCH_THRESHOLD,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let text = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| o.text.clone())
            .unwrap_or_default();
        let used_rotation_deg = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| o.used_rotation_deg)
            .unwrap_or(0);
        let used_roi_crop = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| o.used_roi_crop)
            .unwrap_or(false);
        let auto_match_no = analyzed
            .auto_match
            .as_ref()
            .map(|(a, _)| a.asset_manage_no.clone());
        let candidates = {
            let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
            build_enriched_candidates(&db, analyzed.candidates, &teacher_work)?
        };
        Ok(OcrResponse {
            text,
            candidates,
            engine: analyzed.engine_name,
            is_sticker: analyzed.is_sticker,
            suggested_role: analyzed.suggested_role.to_string(),
            reason: analyzed.classification_reason,
            auto_match_no,
            used_rotation_deg,
            used_roi_crop,
        })
    })
    .await;
    match result {
        Ok(Ok(resp)) => {
            st.log_as(
                &teacher,
                format!(
                    "[OCR] sticker={} text={} candidates={}",
                    resp.is_sticker,
                    resp.text.chars().take(40).collect::<String>(),
                    resp.candidates.len()
                ),
            );
            Json(resp).into_response()
        }
        Ok(Err((code, msg))) => err(code, msg),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("판독 작업 실패: {e}")),
    }
}

/// 다중 사진 일괄 업로드용 단건 AI 분석 API.
/// 클라이언트가 선택한 여러 장을 순차 전송하면 서버 내장 AI(PP-OCRv5+QR+ROI)가
/// 스티커 사진 vs 비-스티커 사진을 자동 분류하고, 신뢰도 충족 스티커 사진은 DB 물품에 자동 첨부,
/// 비-스티커 또는 저신뢰도 사진은 수동 매칭 검수용 후보 목록을 반환한다.
async fn batch_analyze(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut file_name = String::new();
    let mut active_loc: Option<String> = None;
    let mut auto_attach = true;
    let mut skip_other_teacher = true;
    let mut threshold = AUTO_MATCH_THRESHOLD;
    let mut auto_status_mode = "keep".to_string();
    let mut client_captured_at = String::new();

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                return err(StatusCode::BAD_REQUEST, format!("업로드 파싱 실패: {e}"));
            }
        };
        match field.name() {
            Some("image") => {
                if file_name.is_empty() {
                    if let Some(fnm) = field.file_name() {
                        if !fnm.trim().is_empty() {
                            file_name = fnm.to_string();
                        }
                    }
                }
                image_bytes = Some(match field.bytes().await {
                    Ok(b) => b.to_vec(),
                    Err(e) => return err(StatusCode::BAD_REQUEST, format!("이미지 읽기 실패: {e}")),
                });
            }
            Some("file_name") => {
                if let Ok(t) = field.text().await {
                    if !t.trim().is_empty() {
                        file_name = t.trim().chars().take(180).collect();
                    }
                }
            }
            Some("loc") => {
                if let Ok(t) = field.text().await {
                    if !t.trim().is_empty() {
                        active_loc = Some(t);
                    }
                }
            }
            Some("auto_attach") => {
                if let Ok(t) = field.text().await {
                    auto_attach =
                        !matches!(t.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no");
                }
            }
            Some("skip_other_teacher") => {
                if let Ok(t) = field.text().await {
                    skip_other_teacher =
                        !matches!(t.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no");
                }
            }
            Some("threshold") => {
                if let Ok(t) = field.text().await {
                    if let Ok(v) = t.trim().parse::<f64>() {
                        if v.is_finite() {
                            threshold = v.clamp(0.70, 0.99);
                        }
                    }
                }
            }
            Some("auto_status_mode") => {
                if let Ok(t) = field.text().await {
                    auto_status_mode = match t.trim() {
                        "disposal_if_eligible" => "disposal_if_eligible".to_string(),
                        "disposal" => "disposal".to_string(),
                        _ => "keep".to_string(),
                    };
                }
            }
            Some("client_captured_at") => {
                if let Ok(t) = field.text().await {
                    client_captured_at = t.trim().chars().take(32).collect();
                }
            }
            _ => {}
        }
    }
    let Some(bytes) = image_bytes else {
        return err(StatusCode::BAD_REQUEST, "image 필드가 없습니다.");
    };
    if file_name.is_empty() {
        file_name = "upload.jpg".to_string();
    }

    let teacher = st.current_teacher(&headers);
    let teacher_work = teacher.clone();
    let permit = match st.ocr_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => return err(StatusCode::SERVICE_UNAVAILABLE, "AI 분석 작업 큐가 닫혔습니다."),
    };
    let engine = st.ocr_engine.clone();
    let db_arc = st.db.clone();
    let file_name_work = file_name.clone();

    let work = tokio::task::spawn_blocking(move || -> Result<BatchAnalyzeResponse, (StatusCode, String)> {
        // 클라이언트 중단 시에도 블로킹 ONNX 추론이 끝날 때까지 세마포어 슬롯을 유지해 과부하 방지
        let _permit = permit;
        let assets = {
            let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
            db.all_assets()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        };
        let analyzed = analyze_image_bytes(
            &bytes,
            &file_name_work,
            engine.as_ref(),
            &assets,
            active_loc.as_deref(),
            threshold,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

        let ocr_text = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| o.text.clone())
            .unwrap_or_default();
        let used_rotation_deg = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| o.used_rotation_deg)
            .unwrap_or(0);
        let used_roi_crop = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| o.used_roi_crop)
            .unwrap_or(false);
        let parsed = analyzed
            .ocr_outcome
            .as_ref()
            .map(|o| {
                let mut class_nos = o.parsed.class_nos_8_8.clone();
                for f in &o.parsed.class_nos_fuzzy {
                    if !class_nos.contains(f) {
                        class_nos.push(f.clone());
                    }
                }
                ParsedSummary {
                    class_nos,
                    acq_dates: o.parsed.acq_dates.clone(),
                    room_numbers: o.parsed.room_numbers.clone(),
                    prices: o.parsed.prices.clone(),
                    model_tokens: o.parsed.model_tokens.clone(),
                }
            })
            .unwrap_or(ParsedSummary {
                class_nos: Vec::new(),
                acq_dates: Vec::new(),
                room_numbers: Vec::new(),
                prices: Vec::new(),
                model_tokens: Vec::new(),
            });
        let top_score = analyzed.candidates.first().map(|(_, s)| *s).unwrap_or(0.0);
        let captured_at = analyzed
            .processed
            .exif
            .captured_at
            .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(client_captured_at);

        let mut outcome: &'static str = "review_needed";
        let mut auto_attached: Option<AutoAttachedInfo> = None;
        let mut conflict_workers: Vec<String> = Vec::new();

        if auto_attach && analyzed.is_sticker {
            if let Some((matched_asset, score)) = analyzed.auto_match.clone() {
                let no = matched_asset.asset_manage_no.clone();
                let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
                // DB 최신 상태를 재조회해 다른 교사(또는 기존 미기록 작업)가 이미 작업했는지 검사한다.
                let latest = db
                    .get_asset(&no)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                    .unwrap_or_else(|| matched_asset.clone());
                let dup = !captured_at.is_empty()
                    && db
                        .has_photo_signature(&no, analyzed.processed.bytes.len() as i64, &captured_at)
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                if dup {
                    outcome = "duplicate_skipped";
                    let dc = latest.disposal_check();
                    auto_attached = Some(AutoAttachedInfo {
                        photo_id: 0,
                        duplicate: true,
                        role: analyzed.suggested_role.to_string(),
                        score,
                        uploaded_by: teacher_work.clone(),
                        asset: latest,
                        disposal_check: dc,
                    });
                } else {
                    let (other_workers, has_unattributed, _) = db
                        .asset_other_work_info(&latest, &teacher_work)
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                    let blocked_by_other =
                        skip_other_teacher && (!other_workers.is_empty() || has_unattributed);
                    if blocked_by_other {
                        conflict_workers = if other_workers.is_empty() {
                            vec!["기존 작업(교사명 미기록)".to_string()]
                        } else {
                            other_workers
                        };
                    } else {
                        let photo_id = db
                            .add_photo_by(
                                &no,
                                analyzed.suggested_role,
                                &analyzed.processed.bytes,
                                &analyzed.processed.thumb_bytes,
                                "image/jpeg",
                                analyzed.processed.width as i64,
                                analyzed.processed.height as i64,
                                &ocr_text,
                                "웹일괄AI매칭",
                                Some(score),
                                &captured_at,
                                &teacher_work,
                            )
                            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

                        if latest.status == STATUS_UNCHECKED {
                            let should_mark = match auto_status_mode.as_str() {
                                "disposal" => true,
                                "disposal_if_eligible" => {
                                    latest.disposal_check().status == DisposalEligibility::Eligible
                                }
                                _ => false,
                            };
                            if should_mark {
                                let _ = db.update_asset_fields_by(
                                    &no,
                                    Some(STATUS_DISPOSAL),
                                    None,
                                    None,
                                    &teacher_work,
                                );
                            }
                        }

                        let fresh = db
                            .get_asset(&no)
                            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                            .unwrap_or(latest);
                        let dc = fresh.disposal_check();
                        outcome = "auto_attached";
                        auto_attached = Some(AutoAttachedInfo {
                            photo_id,
                            duplicate: false,
                            role: analyzed.suggested_role.to_string(),
                            score,
                            uploaded_by: teacher_work.clone(),
                            asset: fresh,
                            disposal_check: dc,
                        });
                    }
                }
            }
        }

        let reason = if outcome == "auto_attached" {
            analyzed.classification_reason
        } else if outcome == "duplicate_skipped" {
            "이미 동일한 사진이 해당 물품에 첨부되어 있어 중복 저장을 건너뛰었습니다.".to_string()
        } else if !conflict_workers.is_empty() {
            format!(
                "⚠️ 다른 교사({})가 이미 작업한 물품입니다 — 중복 작업 방지를 위해 수동 확인으로 보냈습니다.",
                conflict_workers.join(", ")
            )
        } else if !auto_attach && analyzed.is_sticker && analyzed.auto_match.is_some() {
            "자동 매칭 옵션이 꺼져 있어 수동 검수 대기열로 이동했습니다 — 아래 추천 후보를 눌러 연결하세요."
                .to_string()
        } else if analyzed.is_sticker && analyzed.candidates.is_empty() {
            "스티커는 감지되었으나 DB에서 일치 후보를 찾지 못했습니다 — 수동 검색으로 연결하세요."
                .to_string()
        } else if analyzed.is_sticker {
            format!(
                "{} — 자동매칭 기준({:.0}%) 미달 또는 유사 후보 경합으로 수동 확인 필요",
                analyzed.classification_reason,
                threshold * 100.0
            )
        } else {
            analyzed.classification_reason
        };

        let candidates = {
            let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
            build_enriched_candidates(&db, analyzed.candidates, &teacher_work)?
        };

        Ok(BatchAnalyzeResponse {
            outcome,
            file_name: file_name_work,
            is_sticker: analyzed.is_sticker,
            photo_kind: photo_kind_str(analyzed.photo_kind),
            suggested_role: analyzed.suggested_role.to_string(),
            reason,
            ocr_text,
            parsed,
            used_rotation_deg,
            used_roi_crop,
            top_score,
            captured_at,
            engine: analyzed.engine_name,
            conflict_workers,
            auto_attached,
            candidates,
        })
    })
    .await;

    match work {
        Ok(Ok(resp)) => {
            match resp.outcome {
                "auto_attached" => {
                    if let Some(ref a) = resp.auto_attached {
                        st.log_as(
                            &teacher,
                            format!(
                                "[일괄자동매칭] {} → {} ({} {:.0}%, #{})",
                                resp.file_name,
                                a.asset.asset_manage_no,
                                a.asset.item_name,
                                a.score * 100.0,
                                a.photo_id
                            ),
                        );
                    }
                }
                "duplicate_skipped" => {
                    st.log_as(&teacher, format!("[일괄중복건너뜀] {}", resp.file_name));
                }
                _ => {
                    st.log_as(
                        &teacher,
                        format!(
                            "[일괄수동검수] {} (스티커={}, 타교사충돌={}, 후보 {}건)",
                            resp.file_name,
                            resp.is_sticker,
                            !resp.conflict_workers.is_empty(),
                            resp.candidates.len()
                        ),
                    );
                }
            }
            Json(resp).into_response()
        }
        Ok(Err((code, msg))) => err(code, msg),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("일괄 AI 분석 작업 실패: {e}"),
        ),
    }
}

fn percent_encode_utf8(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn parse_hwpx_mode(mode: &str, location: &str) -> HwpxMode {
    match mode.trim() {
        "disposal" | "불용대상만" => HwpxMode::Disposal,
        "done" | "전체 실사완료분" => HwpxMode::Done,
        "unchecked" | "미확인만" => HwpxMode::Unchecked,
        "location" | "특정 교실" => HwpxMode::Location(location.trim().to_string()),
        _ => HwpxMode::All,
    }
}

fn require_logged_in(st: &AppState, headers: &HeaderMap) -> Result<(String, bool), Response> {
    if let Some((teacher, is_admin)) = st.session_info(headers) {
        if !teacher.trim().is_empty() {
            return Ok((teacher, is_admin));
        }
    }
    Err(err(
        StatusCode::UNAUTHORIZED,
        "교사명(또는 관리자)으로 로그인한 후 이용할 수 있습니다.",
    ))
}

fn require_admin(st: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    if st.is_admin_session(headers) {
        Ok(())
    } else {
        Err(err(
            StatusCode::FORBIDDEN,
            "관리자(admin) 로그인이 필요한 기능입니다.",
        ))
    }
}

#[derive(Serialize)]
struct ExportMetaResponse {
    org: String,
    title: String,
    date: String,
    dept: String,
    usage: String,
    account: String,
    opinion: String,
    unit: String,
    amount_unit: String,
    replace_from: String,
    is_admin: bool,
    location_stats: Vec<(String, usize, usize)>,
    by_teacher: Vec<school_core::model::TeacherStat>,
}

/// HWPX/엑셀 출력 설정 기본값 + 보관장소별·교사별 통계 조회 (교사·관리자 모두 이용 가능).
async fn export_meta(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let (_teacher, is_admin) = match require_logged_in(&st, &headers) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || -> school_core::CoreResult<ExportMetaResponse> {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        let unit = {
            let u = db.meta_get("hwpx_unit")?;
            if u.trim().is_empty() {
                "개".to_string()
            } else {
                u
            }
        };
        let amount_unit = {
            let a = db.meta_get("hwpx_amount_unit")?;
            if a.trim().is_empty() {
                "(금액단위 : 원)".to_string()
            } else {
                a
            }
        };
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let location_stats = db.location_stats()?;
        let by_teacher = db.stats()?.by_teacher;
        Ok(ExportMetaResponse {
            org: db.meta_get("기관명")?,
            title: db.meta_get("hwpx_title")?,
            date,
            dept: db.meta_get("hwpx_dept")?,
            usage: db.meta_get("hwpx_usage")?,
            account: db.meta_get("hwpx_account")?,
            opinion: db.meta_get("hwpx_opinion")?,
            unit,
            amount_unit,
            replace_from: db.meta_get("hwpx_replace_from")?,
            is_admin,
            location_stats,
            by_teacher,
        })
    })
    .await;
    match res {
        Ok(Ok(m)) => Json(m).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("설정 조회 실패: {e}")),
    }
}

#[derive(Deserialize)]
struct ExportCandidatesBody {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    location: String,
    #[serde(default)]
    photo_only: bool,
}

#[derive(Serialize)]
struct ExportTeacherBucket {
    key: String,
    label: String,
    count: usize,
    is_me: bool,
}

#[derive(Serialize)]
struct ExportCandidateItem {
    asset_manage_no: String,
    asset_class_no: String,
    item_name: String,
    spec: String,
    location: String,
    status: String,
    acq_date: String,
    acq_price: i64,
    photo_count: i64,
    workers: Vec<String>,
    has_unattributed_work: bool,
    elig_status: String,
    elig_text: String,
}

#[derive(Serialize)]
struct ExportCandidatesResponse {
    total: usize,
    chunk_size: usize,
    teachers: Vec<ExportTeacherBucket>,
    items: Vec<ExportCandidateItem>,
}

/// 출력 대상 물품 목록 및 교사별 건수 미리보기 (본인 + 타교사 작업 물품 체크박스 선택용).
async fn export_candidates(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<ExportCandidatesBody>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let (teacher, _is_admin) = match require_logged_in(&st, &headers) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mode = parse_hwpx_mode(&body.mode, &body.location);
    let photo_only = body.photo_only;
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || -> school_core::CoreResult<ExportCandidatesResponse> {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        let rows = collect_rows_filtered(&db, &mode, photo_only, None, None)?;
        let nos: Vec<String> = rows
            .iter()
            .map(|r| r.asset.asset_manage_no.clone())
            .collect();
        let photo_counts = db.photo_counts_for(&nos)?;
        let workers_map = db.asset_workers_for(&nos)?;
        let today = chrono::Local::now().date_naive();

        let mut teacher_counts: HashMap<String, usize> = HashMap::new();
        let mut unattr_count = 0usize;
        let mut unworked_count = 0usize;
        let mut items = Vec::with_capacity(rows.len());

        for r in rows {
            let a = r.asset;
            let pc = photo_counts.get(&a.asset_manage_no).copied().unwrap_or(0);
            let workers = workers_map
                .get(&a.asset_manage_no)
                .cloned()
                .unwrap_or_default();
            let has_unattr = workers.is_empty()
                && (a.status != STATUS_UNCHECKED
                    || pc > 0
                    || !a.actual_location.trim().is_empty()
                    || !a.remark.trim().is_empty());
            if workers.is_empty() {
                if has_unattr {
                    unattr_count += 1;
                } else {
                    unworked_count += 1;
                }
            } else {
                for w in &workers {
                    *teacher_counts.entry(w.clone()).or_insert(0) += 1;
                }
            }
            let dc = a.disposal_check_on(today);
            let elig_status = match dc.status {
                DisposalEligibility::Eligible => "eligible",
                DisposalEligibility::NotYet => "not_yet",
                DisposalEligibility::Unknown => "unknown",
            }
            .to_string();
            items.push(ExportCandidateItem {
                location: a.effective_display_location(),
                asset_manage_no: a.asset_manage_no,
                asset_class_no: a.asset_class_no,
                item_name: a.item_name,
                spec: a.spec,
                status: a.status,
                acq_date: a.acq_date,
                acq_price: a.acq_price,
                photo_count: pc,
                workers,
                has_unattributed_work: has_unattr,
                elig_status,
                elig_text: dc.short_text,
            });
        }

        let mut named: Vec<(String, usize)> = teacher_counts.into_iter().collect();
        named.sort_by(|a, b| {
            let a_me = a.0 == teacher;
            let b_me = b.0 == teacher;
            b_me.cmp(&a_me).then_with(|| b.1.cmp(&a.1)).then_with(|| a.0.cmp(&b.0))
        });

        let mut teachers: Vec<ExportTeacherBucket> = named
            .into_iter()
            .map(|(name, count)| {
                let is_me = name == teacher;
                ExportTeacherBucket {
                    key: name.clone(),
                    label: name,
                    count,
                    is_me,
                }
            })
            .collect();
        if unattr_count > 0 {
            teachers.push(ExportTeacherBucket {
                key: "__unattributed__".to_string(),
                label: "기존 작업(미기록)".to_string(),
                count: unattr_count,
                is_me: false,
            });
        }
        if unworked_count > 0 {
            teachers.push(ExportTeacherBucket {
                key: "__unworked__".to_string(),
                label: "미작업 물품".to_string(),
                count: unworked_count,
                is_me: false,
            });
        }

        Ok(ExportCandidatesResponse {
            total: items.len(),
            chunk_size: HWPX_CHUNK,
            teachers,
            items,
        })
    })
    .await;
    match res {
        Ok(Ok(data)) => Json(data).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("후보 조회 실패: {e}")),
    }
}

/// 웹에서 HWPX 불용결정조서를 직접 생성해 다운로드한다 (교사·관리자 모두 이용 가능).
/// 다른 교사의 작업까지 교사별·개별 체크박스로 선택해 한꺼번에 출력할 수 있다.
/// 100건 이하는 `.hwpx` 단일 파일, 100건 초과(분할)는 `.zip` 묶음으로 즉시 내려받는다.
async fn export_hwpx(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let (teacher, _is_admin) = match require_logged_in(&st, &headers) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut meta = HwpxMeta::default();
    let mut mode_str = "disposal".to_string();
    let mut loc_str = String::new();
    let mut photo_only = true;
    let mut workers_filter: Option<Vec<String>> = None;
    let mut asset_nos_filter: Option<Vec<String>> = None;
    let mut custom_template: Option<Vec<u8>> = None;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("HWPX 요청 파싱 실패: {e}")),
        };
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "template" => {
                if let Ok(b) = field.bytes().await {
                    if !b.is_empty() {
                        custom_template = Some(b.to_vec());
                    }
                }
            }
            "org" => meta.org = field.text().await.unwrap_or_default(),
            "title" => meta.title = field.text().await.unwrap_or_default(),
            "date" => meta.date = field.text().await.unwrap_or_default(),
            "dept" => meta.dept = field.text().await.unwrap_or_default(),
            "usage" => meta.usage = field.text().await.unwrap_or_default(),
            "account" => meta.account = field.text().await.unwrap_or_default(),
            "opinion" => meta.opinion = field.text().await.unwrap_or_default(),
            "unit" => meta.unit = field.text().await.unwrap_or_default(),
            "amount_unit" => meta.amount_unit = field.text().await.unwrap_or_default(),
            "replace_from" => meta.replace_from = field.text().await.unwrap_or_default(),
            "mode" => mode_str = field.text().await.unwrap_or_else(|_| "disposal".into()),
            "location" => loc_str = field.text().await.unwrap_or_default(),
            "photo_only" => {
                let t = field.text().await.unwrap_or_default();
                photo_only = !matches!(t.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no");
            }
            "workers" => {
                let t = field.text().await.unwrap_or_default();
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
                        workers_filter = Some(list);
                    } else {
                        return err(StatusCode::BAD_REQUEST, "workers 파라미터 형식이 올바르지 않습니다.");
                    }
                }
            }
            "asset_nos" => {
                let t = field.text().await.unwrap_or_default();
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
                        asset_nos_filter = Some(list);
                    } else {
                        return err(StatusCode::BAD_REQUEST, "asset_nos 파라미터 형식이 올바르지 않습니다.");
                    }
                }
            }
            _ => {}
        }
    }

    let mode = parse_hwpx_mode(&mode_str, &loc_str);
    let db_arc = st.db.clone();
    let work = tokio::task::spawn_blocking(
        move || -> Result<(String, &'static str, Vec<u8>, usize, usize), (StatusCode, String)> {
            let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
            // 편집한 학교명·제목·사용용도 등 메타를 DB에 저장
            let save_meta = |k: &str, v: &str| {
                if !v.trim().is_empty() {
                    let _ = db.meta_set(k, v.trim());
                }
            };
            save_meta("기관명", &meta.org);
            save_meta("hwpx_dept", &meta.dept);
            save_meta("hwpx_title", &meta.title);
            save_meta("hwpx_usage", &meta.usage);
            save_meta("hwpx_account", &meta.account);
            save_meta("hwpx_opinion", &meta.opinion);
            save_meta("hwpx_unit", &meta.unit);
            save_meta("hwpx_amount_unit", &meta.amount_unit);
            save_meta("hwpx_replace_from", &meta.replace_from);

            let rows = collect_rows_filtered(
                &db,
                &mode,
                photo_only,
                workers_filter.as_deref(),
                asset_nos_filter.as_deref(),
            )
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let row_count = rows.len();
            if row_count == 0 {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "선택된 조건에 맞는 출력 대상 물품이 없습니다. (교사/물품 체크 또는 '사진 있는 물품만' 옵션을 확인하세요)"
                        .to_string(),
                ));
            }
            let tpl: &[u8] = custom_template.as_deref().unwrap_or(DEFAULT_HWPX_TEMPLATE);
            let files = generate_hwpx_files_from_rows(tpl, &rows, &meta)
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let file_count = files.len();
            if file_count == 1 {
                let (fname, bytes) = files.into_iter().next().unwrap();
                Ok((fname, "application/hwp+zip", bytes, row_count, file_count))
            } else {
                let stamp = chrono::Local::now().format("%Y%m%d").to_string();
                let zbytes = pack_hwpx_zip(&files)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                Ok((
                    format!("불용결정조서_{stamp}_분할{file_count}개.zip"),
                    "application/zip",
                    zbytes,
                    row_count,
                    file_count,
                ))
            }
        },
    )
    .await;

    match work {
        Ok(Ok((fname, mime, bytes, rcnt, fcnt))) => {
            st.log_as(
                &teacher,
                format!(
                    "[HWPX생성] {fname} ({rcnt}건, {fcnt}개 파일, {}KB)",
                    bytes.len() / 1024
                ),
            );
            let enc = percent_encode_utf8(&fname);
            let fallback = if fname.ends_with(".zip") {
                "disposal_report.zip"
            } else {
                "disposal_report.hwpx"
            };
            let cd = format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{enc}");
            let mut resp = (StatusCode::OK, bytes).into_response();
            let h = resp.headers_mut();
            if let Ok(v) = HeaderValue::from_str(mime) {
                h.insert(header::CONTENT_TYPE, v);
            }
            if let Ok(v) = HeaderValue::from_str(&cd) {
                h.insert(header::CONTENT_DISPOSITION, v);
            }
            h.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            if let Ok(v) = HeaderValue::from_str(&enc) {
                h.insert("x-export-filename", v);
            }
            if let Ok(v) = HeaderValue::from_str(&rcnt.to_string()) {
                h.insert("x-export-count", v);
            }
            resp
        }
        Ok(Err((code, msg))) => err(code, msg),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("HWPX 생성 실패: {e}")),
    }
}

#[derive(Deserialize)]
struct ExportXlsxBody {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    location: String,
    #[serde(default)]
    photo_only: bool,
    #[serde(default)]
    workers: Option<Vec<String>>,
    #[serde(default)]
    asset_nos: Option<Vec<String>>,
}

/// 결과 엑셀(.xlsx) 웹 다운로드 (교사·관리자 모두 이용 가능, 선택 교사/물품 필터 지원).
async fn export_xlsx(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<ExportXlsxBody>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    let (teacher, _is_admin) = match require_logged_in(&st, &headers) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mode = parse_hwpx_mode(&body.mode, &body.location);
    let photo_only = body.photo_only;
    let workers = body.workers;
    let asset_nos = body.asset_nos;
    let db_arc = st.db.clone();
    let work = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        export_result_xlsx_bytes_filtered(
            &db,
            &mode,
            photo_only,
            workers.as_deref(),
            asset_nos.as_deref(),
        )
    })
    .await;
    match work {
        Ok(Ok((count, bytes))) => {
            if count == 0 {
                return err(StatusCode::BAD_REQUEST, "조건에 맞는 엑셀 출력 대상 물품이 없습니다.");
            }
            let stamp = chrono::Local::now().format("%Y%m%d").to_string();
            let fname = format!("물품실사결과_{stamp}.xlsx");
            st.log_as(&teacher, format!("[엑셀출력] {fname} ({count}건)"));
            let enc = percent_encode_utf8(&fname);
            let cd = format!("attachment; filename=\"disposal_result.xlsx\"; filename*=UTF-8''{enc}");
            let mut resp = (StatusCode::OK, bytes).into_response();
            let h = resp.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(
                    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                ),
            );
            if let Ok(v) = HeaderValue::from_str(&cd) {
                h.insert(header::CONTENT_DISPOSITION, v);
            }
            h.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            if let Ok(v) = HeaderValue::from_str(&enc) {
                h.insert("x-export-filename", v);
            }
            if let Ok(v) = HeaderValue::from_str(&count.to_string()) {
                h.insert("x-export-count", v);
            }
            resp
        }
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("엑셀 출력 실패: {e}")),
    }
}

/// 관리자용 일괄 상태 전환: 사진이 첨부된 '미확인' 물품을 모두 '불용대상'으로 전환.
async fn admin_bulk_mark_disposal(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let chk = st.check_pin(&headers, &q, Some(peer.ip()));
    if chk != PinCheck::Ok {
        return pin_reject(chk);
    }
    if let Err(resp) = require_admin(&st, &headers) {
        return resp;
    }
    let db_arc = st.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let db = db_arc.lock().unwrap_or_else(|e| e.into_inner());
        db.mark_photo_unchecked_as_disposal()
    })
    .await;
    match res {
        Ok(Ok(n)) => {
            st.log_as("admin", format!("[일괄전환] 사진 있는 미확인 {n}건 → 불용대상"));
            Json(serde_json::json!({"ok": true, "updated": n})).into_response()
        }
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("일괄 전환 실패: {e}")),
    }
}

/// 이미 바인딩된 std TcpListener로 서버를 실행한다 (GUI에서 포트 충돌을 시작 즉시 감지하기 위함).
pub async fn serve_with_std_listener(
    state: AppState,
    std_listener: std::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    let app = router(state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    Ok(())
}

/// 서버를 끝까지 실행한다. shutdown으로 중단 가능.
pub async fn serve_forever(
    state: AppState,
    addr: std::net::SocketAddr,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn pin_rate_limit_blocks_after_threshold_ignoring_spoofed_xff() {
        let db = Db::open_in_memory().unwrap();
        let st = AppState::new(db, None);
        st.set_pin("123456");
        let peer = Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)));
        let q = HashMap::new();
        for i in 0..PIN_FAIL_LIMIT {
            let mut h = HeaderMap::new();
            h.insert("x-pin", "000000".parse().unwrap());
            // 공격자가 X-Forwarded-For를 매번 바꿔도 비-루프백 피어에서는 무시된다
            h.insert("x-forwarded-for", format!("10.0.0.{i}").parse().unwrap());
            assert_eq!(st.check_pin(&h, &q, peer), PinCheck::Unauthorized);
        }
        let mut h = HeaderMap::new();
        h.insert("x-pin", "123456".parse().unwrap());
        h.insert("x-forwarded-for", "10.0.0.99".parse().unwrap());
        assert_eq!(st.check_pin(&h, &q, peer), PinCheck::RateLimited);
    }

    #[test]
    fn tailscale_headers_trusted_only_from_loopback() {
        let mut h = HeaderMap::new();
        h.insert("tailscale-user-login", "teacher@example.com".parse().unwrap());
        assert!(is_https_request(&h));
        let lan = Some(IpAddr::V4(Ipv4Addr::new(192, 168, 0, 10)));
        assert_eq!(client_key(&h, lan), "192.168.0.10");
        let loopback = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(client_key(&h, loopback), "ts:teacher@example.com");

        let mut funnel_h = HeaderMap::new();
        funnel_h.insert("x-forwarded-proto", "https".parse().unwrap());
        funnel_h.insert("x-forwarded-for", "1.2.3.4, 203.0.113.9".parse().unwrap());
        assert!(is_https_request(&funnel_h));
        assert_eq!(client_key(&funnel_h, loopback), "xff:203.0.113.9");
    }

    #[test]
    fn session_cookie_authenticates_without_pin_header() {
        let db = Db::open_in_memory().unwrap();
        let st = AppState::with_ocr_engine(db, None, Arc::new(MockOcr));
        st.set_pin("654321");
        let tok = st.create_session("김영희".into());
        assert!(tok.is_ascii() && tok.len() == 64);
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            format!("{SESSION_COOKIE_NAME}={tok}").parse().unwrap(),
        );
        let q = HashMap::new();
        assert_eq!(
            st.check_pin(&h, &q, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))),
            PinCheck::Ok
        );
        assert_eq!(st.session_teacher(&h).as_deref(), Some("김영희"));
        // PIN 변경 시 기존 세션은 즉시 무효화되어야 한다
        st.set_pin("999999");
        assert_eq!(
            st.check_pin(&h, &q, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))),
            PinCheck::Unauthorized
        );
    }

    struct MockOcr;
    impl OcrEngine for MockOcr {
        fn name(&self) -> &'static str {
            "MockOCR"
        }
        fn status_note(&self) -> String {
            "mock".into()
        }
        fn recognize(&self, path: &std::path::Path, _bytes: &[u8]) -> Option<String> {
            let name = path.to_string_lossy();
            if name.contains("sticker") {
                Some("44101501-23234323\n취득일자 2020-01-30(5년)\n/307전담교사실2".into())
            } else {
                Some("SAMSUNG\nWIFI".into())
            }
        }
    }

    /// 최소 유효 1x1 흰색 PNG (68바이트)
    fn tiny_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59,
            0xE7, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    async fn http_raw(
        addr: SocketAddr,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> (String, serde_json::Value) {
        use std::io::{Read, Write};
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        if let Some(c) = cookie {
            req.push_str(&format!("Cookie: {c}\r\n"));
        }
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()));
        let resp = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.write_all(req.as_bytes()).unwrap();
            if !body.is_empty() {
                stream.write_all(&body).unwrap();
            }
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).unwrap();
            buf
        })
        .await
        .unwrap();
        let text = String::from_utf8(resp).unwrap();
        let (head, json_body) = text.split_once("\r\n\r\n").expect("HTTP response split");
        let val = serde_json::from_str(json_body).unwrap_or_else(|_| serde_json::json!({}));
        (head.to_string(), val)
    }

    async fn post_batch_multipart_with_cookie(
        addr: SocketAddr,
        file_name: &str,
        img: &[u8],
        extra_fields: &[(&str, &str)],
        cookie: Option<&str>,
    ) -> serde_json::Value {
        let boundary = "----SchoolBatchTestBoundary7MA4YWxkTrZu0gW";
        let mut body: Vec<u8> = Vec::new();
        for (k, v) in extra_fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{file_name}\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(img);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let ct = format!("multipart/form-data; boundary={boundary}");
        let (head, val) = http_raw(addr, "POST", "/api/batch/analyze", cookie, Some(&ct), body).await;
        assert!(head.contains("200 OK"), "unexpected status: {head}\n{val}");
        val
    }

    async fn post_batch_multipart(
        addr: SocketAddr,
        file_name: &str,
        img: &[u8],
        extra_fields: &[(&str, &str)],
    ) -> serde_json::Value {
        post_batch_multipart_with_cookie(addr, file_name, img, extra_fields, None).await
    }

    fn extract_set_cookie_pair(head: &str) -> String {
        for line in head.lines() {
            let low = line.to_ascii_lowercase();
            if low.starts_with("set-cookie:") {
                let val = line.split_once(':').unwrap().1.trim();
                return val.split(';').next().unwrap().trim().to_string();
            }
        }
        panic!("Set-Cookie header not found in:\n{head}");
    }

    #[tokio::test]
    async fn batch_analyze_auto_attaches_sticker_dedups_and_routes_non_sticker() {
        let db = Db::open_in_memory().unwrap();
        let asset = school_core::model::Asset {
            asset_manage_no: "44101501-23234323-20200130-1".into(),
            asset_class_no: "44101501-23234323".into(),
            item_name: "복사기".into(),
            spec: "Canon".into(),
            acq_date: "2020-01-30".into(),
            acq_price: 3_760_190,
            qty: 1,
            unit_price: 3_760_190,
            location: "307 전담교사실2".into(),
            dept_name: "전공과정".into(),
            orig_status: "운용중".into(),
            life_years: "5".into(),
            status: STATUS_UNCHECKED.into(),
            ..Default::default()
        };
        db.upsert_assets(&[asset]).unwrap();
        db.update_asset_fields(
            "56101530-20855752-20081015-2",
            Some(STATUS_DISPOSAL),
            None,
            Some("노후화"),
        )
        .unwrap();
        let st = AppState::with_ocr_engine(db, None, Arc::new(MockOcr));
        let st_check = st.clone();

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(async move {
            let _ = serve_with_std_listener(st, std_listener, async move {
                let _ = rx.await;
            })
            .await;
        });

        let png = tiny_png();
        // 1) 스티커 사진 + disposal_if_eligible -> 자동 매칭 & 불용대상 전환
        let r1 = post_batch_multipart(
            addr,
            "sticker_canon.png",
            &png,
            &[
                ("auto_attach", "true"),
                ("auto_status_mode", "disposal_if_eligible"),
                ("client_captured_at", "2026-12-13T10:00:00"),
            ],
        )
        .await;
        assert_eq!(r1["outcome"], "auto_attached");
        assert_eq!(r1["is_sticker"], true);
        assert_eq!(
            r1["auto_attached"]["asset"]["asset_manage_no"],
            "44101501-23234323-20200130-1"
        );
        assert_eq!(r1["auto_attached"]["asset"]["status"], STATUS_DISPOSAL);

        // 2) 동일 사진·시각 재전송 -> duplicate_skipped (중복 저장 차단)
        let r2 = post_batch_multipart(
            addr,
            "sticker_canon.png",
            &png,
            &[
                ("auto_attach", "true"),
                ("client_captured_at", "2026-12-13T10:00:00"),
            ],
        )
        .await;
        assert_eq!(r2["outcome"], "duplicate_skipped");

        // 3) 스티커 없는 외형 사진 -> is_sticker=false, review_needed (자동 첨부 금지)
        let r3 = post_batch_multipart(
            addr,
            "whole_device.png",
            &png,
            &[
                ("auto_attach", "true"),
                ("client_captured_at", "2026-12-13T10:00:05"),
            ],
        )
        .await;
        assert_eq!(r3["outcome"], "review_needed");
        assert_eq!(r3["is_sticker"], false);
        assert!(r3["auto_attached"].is_null());

        // DB에는 스티커 사진 1장만 저장되어 있어야 한다
        {
            let db = st_check.db.lock().unwrap();
            assert_eq!(db.stats().unwrap().photos, 1);
        }

        let _ = tx.send(());
        let _ = srv.await;
    }

    #[tokio::test]
    async fn teacher_login_isolation_and_other_teacher_conflict_guard() {
        let db = Db::open_in_memory().unwrap();
        let asset = school_core::model::Asset {
            asset_manage_no: "44101501-23234323-20200130-1".into(),
            asset_class_no: "44101501-23234323".into(),
            item_name: "복사기".into(),
            spec: "Canon".into(),
            acq_date: "2020-01-30".into(),
            acq_price: 3_760_190,
            qty: 1,
            unit_price: 3_760_190,
            location: "307 전담교사실2".into(),
            dept_name: "전공과정".into(),
            orig_status: "운용중".into(),
            life_years: "5".into(),
            status: STATUS_UNCHECKED.into(),
            ..Default::default()
        };
        db.upsert_assets(&[asset]).unwrap();
        db.update_asset_fields(
            "56101530-20855752-20081015-2",
            Some(STATUS_DISPOSAL),
            None,
            Some("노후화"),
        )
        .unwrap();
        let st = AppState::with_ocr_engine(db, None, Arc::new(MockOcr));

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(async move {
            let _ = serve_with_std_listener(st, std_listener, async move {
                let _ = rx.await;
            })
            .await;
        });

        // 1) PIN 미설정 서버에서 교사명만으로 한글 로그인 (김영희, 박철수)
        let (h_a, j_a) = http_raw(
            addr,
            "POST",
            "/api/auth",
            None,
            Some("application/json"),
            serde_json::json!({"teacher": "김영희"}).to_string().into_bytes(),
        )
        .await;
        assert!(h_a.contains("200 OK"), "{h_a}");
        assert_eq!(j_a["teacher"], "김영희");
        let cookie_a = extract_set_cookie_pair(&h_a);

        let (h_b, j_b) = http_raw(
            addr,
            "POST",
            "/api/auth",
            None,
            Some("application/json"),
            serde_json::json!({"teacher": "박철수"}).to_string().into_bytes(),
        )
        .await;
        assert!(h_b.contains("200 OK"), "{h_b}");
        assert_eq!(j_b["teacher"], "박철수");
        let cookie_b = extract_set_cookie_pair(&h_b);

        // 2) 김영희 교사가 스티커 사진 일괄 업로드 → 자동매칭·첨부 성공
        let png = tiny_png();
        let r_a = post_batch_multipart_with_cookie(
            addr,
            "sticker_canon.png",
            &png,
            &[
                ("auto_attach", "true"),
                ("auto_status_mode", "disposal_if_eligible"),
                ("client_captured_at", "2026-12-13T11:00:00"),
            ],
            Some(&cookie_a),
        )
        .await;
        assert_eq!(r_a["outcome"], "auto_attached");
        assert_eq!(r_a["auto_attached"]["uploaded_by"], "김영희");
        assert_eq!(r_a["auto_attached"]["asset"]["updated_by"], "김영희");

        // 3) 박철수 교사가 동일 물품 스티커를 올리면 타교사 작업 감지 → 자동첨부 차단 + 수동검수로 분기
        let r_b = post_batch_multipart_with_cookie(
            addr,
            "sticker_canon_b.png",
            &png,
            &[
                ("auto_attach", "true"),
                ("client_captured_at", "2026-12-13T11:05:00"),
            ],
            Some(&cookie_b),
        )
        .await;
        assert_eq!(r_b["outcome"], "review_needed");
        assert_eq!(r_b["conflict_workers"][0], "김영희");
        assert!(r_b["auto_attached"].is_null());

        // 4) 박철수 교사가 상세 조회 시 other_workers에 김영희가 표시됨
        let (h_det, det) = http_raw(
            addr,
            "GET",
            "/api/assets/44101501-23234323-20200130-1",
            Some(&cookie_b),
            None,
            Vec::new(),
        )
        .await;
        assert!(h_det.contains("200 OK"));
        assert_eq!(det["other_workers"][0], "김영희");

        // 5) 박철수 교사가 오래된 expected_updated_at으로 PATCH 시 409 Conflict 반환
        let (h_conf, j_conf) = http_raw(
            addr,
            "PATCH",
            "/api/assets/44101501-23234323-20200130-1",
            Some(&cookie_b),
            Some("application/json"),
            serde_json::json!({
                "status": "운용중",
                "expected_updated_at": "2020-01-01T00:00:00"
            })
            .to_string()
            .into_bytes(),
        )
        .await;
        assert!(h_conf.contains("409"), "expected 409 conflict: {h_conf}\n{j_conf}");
        assert_eq!(j_conf["conflict_teacher"], "김영희");

        // 6) /api/stats 교사별 작업 통계 확인
        let (h_st, st_json) =
            http_raw(addr, "GET", "/api/stats", Some(&cookie_a), None, Vec::new()).await;
        assert!(h_st.contains("200 OK"));
        assert_eq!(st_json["by_teacher"][0]["teacher"], "김영희");
        assert_eq!(st_json["by_teacher"][0]["assets_worked"], 1);
        assert_eq!(st_json["by_teacher"][0]["photos_uploaded"], 1);

        let _ = tx.send(());
        let _ = srv.await;
    }

    async fn http_raw_bytes(
        addr: SocketAddr,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> (String, Vec<u8>) {
        use std::io::{Read, Write};
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        if let Some(c) = cookie {
            req.push_str(&format!("Cookie: {c}\r\n"));
        }
        if let Some(ct) = content_type {
            req.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()));
        let resp = tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.write_all(req.as_bytes()).unwrap();
            if !body.is_empty() {
                stream.write_all(&body).unwrap();
            }
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).unwrap();
            buf
        })
        .await
        .unwrap();
        let split = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let head = String::from_utf8_lossy(&resp[..split]).to_string();
        let raw_body = resp[split + 4..].to_vec();
        (head, raw_body)
    }

    fn read_hwpx_section0_xml(hwpx_bytes: &[u8]) -> String {
        use std::io::Read;
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(hwpx_bytes)).expect("valid hwpx zip");
        let mut f = z.by_name("Contents/section0.xml").expect("section0.xml present");
        let mut xml = String::new();
        f.read_to_string(&mut xml).expect("utf-8 section0.xml");
        xml
    }

    #[tokio::test]
    async fn teacher_cross_select_and_admin_bulk_hwpx_xlsx_download() {
        let db = Db::open_in_memory().unwrap();
        let a_kim = school_core::model::Asset {
            asset_manage_no: "56101530-20855752-20081015-2".into(),
            asset_class_no: "56101530-20855752".into(),
            item_name: "캐비닛".into(),
            spec: "SOA-9".into(),
            acq_date: "2008-10-15".into(),
            acq_price: 288_000,
            qty: 2,
            unit_price: 144_000,
            location: "302 음악실(중고)".into(),
            dept_name: "고등과정부".into(),
            orig_status: "운용중".into(),
            life_years: "8".into(),
            status: STATUS_DISPOSAL.into(),
            remark: "노후화".into(),
            ..Default::default()
        };
        let a_park = school_core::model::Asset {
            asset_manage_no: "44101501-23234323-20200130-1".into(),
            asset_class_no: "44101501-23234323".into(),
            item_name: "복사기".into(),
            spec: "Canon".into(),
            acq_date: "2020-01-30".into(),
            acq_price: 3_760_190,
            qty: 1,
            unit_price: 3_760_190,
            location: "307 전담교사실2".into(),
            dept_name: "전공과정".into(),
            orig_status: "운용중".into(),
            life_years: "5".into(),
            status: STATUS_DISPOSAL.into(),
            remark: "고장".into(),
            ..Default::default()
        };
        let a_other = school_core::model::Asset {
            asset_manage_no: "56122001-23457416-20190301-1".into(),
            asset_class_no: "56122001-23457416".into(),
            item_name: "실험대".into(),
            spec: "LAB-2".into(),
            acq_date: "2019-03-01".into(),
            acq_price: 900_000,
            qty: 1,
            unit_price: 900_000,
            location: "205 과학실".into(),
            dept_name: "중등과정부".into(),
            orig_status: "운용중".into(),
            life_years: "10".into(),
            status: STATUS_DISPOSAL.into(),
            remark: "미선택".into(),
            ..Default::default()
        };
        db.upsert_assets(&[a_kim, a_park, a_other]).unwrap();
        db.update_asset_fields_by(
            "56101530-20855752-20081015-2",
            Some(STATUS_DISPOSAL),
            None,
            Some("노후화"),
            "김영희",
        )
        .unwrap();
        db.update_asset_fields_by(
            "44101501-23234323-20200130-1",
            Some(STATUS_DISPOSAL),
            None,
            Some("고장"),
            "박철수",
        )
        .unwrap();
        db.update_asset_fields_by(
            "56122001-23457416-20190301-1",
            Some(STATUS_DISPOSAL),
            None,
            Some("미선택"),
            "이민수",
        )
        .unwrap();

        let st = AppState::with_ocr_engine(db, None, Arc::new(MockOcr));

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(async move {
            let _ = serve_with_std_listener(st, std_listener, async move {
                let _ = rx.await;
            })
            .await;
        });

        // 0) 미로그인 상태 -> /api/export/meta 401 Unauthorized (작업자 식별 필요)
        let (h_unauth, _) = http_raw(addr, "GET", "/api/export/meta", None, None, Vec::new()).await;
        assert!(h_unauth.contains("401"), "expected 401 for unauthenticated: {h_unauth}");

        // 1) admin 틀린 비밀번호 -> 401
        let (h_bad, _) = http_raw(
            addr,
            "POST",
            "/api/auth",
            None,
            Some("application/json"),
            serde_json::json!({"teacher": "admin", "password": "wrong"}).to_string().into_bytes(),
        )
        .await;
        assert!(h_bad.contains("401"), "expected 401: {h_bad}");

        // 2) 일반 교사(김영희) 로그인 -> /api/export/meta, /api/export/candidates, /api/export/hwpx, /api/export/xlsx 모두 200 OK
        let (h_t, _) = http_raw(
            addr,
            "POST",
            "/api/auth",
            None,
            Some("application/json"),
            serde_json::json!({"teacher": "김영희"}).to_string().into_bytes(),
        )
        .await;
        assert!(h_t.contains("200 OK"), "{h_t}");
        let cookie_t = extract_set_cookie_pair(&h_t);

        let (h_meta, j_meta) =
            http_raw(addr, "GET", "/api/export/meta", Some(&cookie_t), None, Vec::new()).await;
        assert!(h_meta.contains("200 OK"), "teacher should access export/meta: {h_meta}");
        assert_eq!(j_meta["is_admin"], false);

        let (h_cand, j_cand) = http_raw(
            addr,
            "POST",
            "/api/export/candidates",
            Some(&cookie_t),
            Some("application/json"),
            serde_json::json!({"mode": "disposal", "photo_only": false})
                .to_string()
                .into_bytes(),
        )
        .await;
        assert!(h_cand.contains("200 OK"), "{h_cand}");
        assert_eq!(j_cand["total"], 3);
        let teacher_keys: Vec<&str> = j_cand["teachers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["key"].as_str().unwrap())
            .collect();
        assert!(teacher_keys.contains(&"김영희"));
        assert!(teacher_keys.contains(&"박철수"));
        assert!(teacher_keys.contains(&"이민수"));

        // 2-a) 김영희 교사가 본인(캐비닛) + 박철수(복사기) 2건만 체크해 한꺼번에 HWPX 다운로드
        let boundary = "----HwpxExportTestBoundary";
        let mut mp = Vec::new();
        for (k, v) in [
            ("org", "행복초등학교"),
            ("dept", "행정실"),
            ("mode", "disposal"),
            ("photo_only", "false"),
            (
                "asset_nos",
                r#"["56101530-20855752-20081015-2","44101501-23234323-20200130-1"]"#,
            ),
        ] {
            mp.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                    .as_bytes(),
            );
        }
        mp.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let (h_hwpx_t, hwpx_bytes_t) = http_raw_bytes(
            addr,
            "POST",
            "/api/export/hwpx",
            Some(&cookie_t),
            Some(&format!("multipart/form-data; boundary={boundary}")),
            mp,
        )
        .await;
        assert!(h_hwpx_t.contains("200 OK"), "teacher should download hwpx: {h_hwpx_t}");
        assert!(hwpx_bytes_t.starts_with(b"PK"), "HWPX는 유효한 ZIP이어야 함");
        let xml_t = read_hwpx_section0_xml(&hwpx_bytes_t);
        assert!(xml_t.contains("캐비닛"), "김영희 작업 물품 포함");
        assert!(xml_t.contains("복사기"), "타교사(박철수) 작업 물품 포함");
        assert!(!xml_t.contains("실험대"), "체크 해제한 물품(이민수) 제외");

        // 2-b) 김영희 교사가 workers 필터로 타교사(박철수) 물품만 단독 다운로드
        let mut mp_w = Vec::new();
        for (k, v) in [
            ("mode", "disposal"),
            ("photo_only", "false"),
            ("workers", r#"["박철수"]"#),
        ] {
            mp_w.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                    .as_bytes(),
            );
        }
        mp_w.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let (h_hwpx_w, hwpx_bytes_w) = http_raw_bytes(
            addr,
            "POST",
            "/api/export/hwpx",
            Some(&cookie_t),
            Some(&format!("multipart/form-data; boundary={boundary}")),
            mp_w,
        )
        .await;
        assert!(h_hwpx_w.contains("200 OK"), "{h_hwpx_w}");
        let xml_w = read_hwpx_section0_xml(&hwpx_bytes_w);
        assert!(!xml_w.contains("캐비닛"));
        assert!(xml_w.contains("복사기"));
        assert!(!xml_w.contains("실험대"));

        // 2-c) 일반 교사 결과 엑셀 다운로드도 가능
        let (h_xlsx_t, xlsx_bytes_t) = http_raw_bytes(
            addr,
            "POST",
            "/api/export/xlsx",
            Some(&cookie_t),
            Some("application/json"),
            serde_json::json!({
                "mode": "disposal",
                "photo_only": false,
                "asset_nos": ["56101530-20855752-20081015-2", "44101501-23234323-20200130-1"]
            })
            .to_string()
            .into_bytes(),
        )
        .await;
        assert!(h_xlsx_t.contains("200 OK"), "{h_xlsx_t}");
        assert!(xlsx_bytes_t.starts_with(b"PK"), "XLSX는 유효한 ZIP이어야 함");

        // 2-d) DB 일괄 변경 API는 여전히 admin 전용 -> 일반 교사 403
        let (h_bulk_forb, _) = http_raw(
            addr,
            "POST",
            "/api/admin/bulk-mark-disposal",
            Some(&cookie_t),
            None,
            Vec::new(),
        )
        .await;
        assert!(h_bulk_forb.contains("403"), "bulk mutation remains admin-only: {h_bulk_forb}");

        // 3) admin / 123admin 로그인 -> bulk API & export 모두 200 OK
        let (h_adm, j_adm) = http_raw(
            addr,
            "POST",
            "/api/auth",
            None,
            Some("application/json"),
            serde_json::json!({"teacher": "admin", "password": "123admin"})
                .to_string()
                .into_bytes(),
        )
        .await;
        assert!(h_adm.contains("200 OK"), "{h_adm}");
        assert_eq!(j_adm["is_admin"], true);
        let cookie_adm = extract_set_cookie_pair(&h_adm);

        let (h_bulk_ok, _) = http_raw(
            addr,
            "POST",
            "/api/admin/bulk-mark-disposal",
            Some(&cookie_adm),
            None,
            Vec::new(),
        )
        .await;
        assert!(h_bulk_ok.contains("200 OK"), "{h_bulk_ok}");

        let _ = tx.send(());
        let _ = srv.await;
    }
}
