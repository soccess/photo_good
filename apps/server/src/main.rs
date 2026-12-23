//! 물품 실사 서버 호스트 (Slint): 엑셀→DB 동기화, DB/PIN 설정,
//! Tailscale Serve/Funnel 터널 제어, 서버 시작·중지, 접속 QR, 실시간 로그.
//! HTTP 서버 본체는 `school-web` 크레이트가 제공한다.
//! Tailscale 모드에서는 127.0.0.1에만 바인딩하여 Tailscale HTTPS 전용 접근을 보장한다.

use school_core::batch::{self, OcrMode};
use school_core::models::{download_missing_models, resolve_models_dir, DownloadScope};
use school_core::{xlsx, Db};
use school_web::netinfo::{self, TailscaleTunnel, TunnelMode};
use school_web::AppState;
use slint::{ComponentHandle, ModelRc, SharedString, StandardListViewItem, Timer, TimerMode, VecModel};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

struct ServerHandle {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    tunnel: Option<TailscaleTunnel>,
}

impl ServerHandle {
    fn stop_all(&mut self) -> Option<String> {
        let mut warn = None;
        if let Some(mut tun) = self.tunnel.take() {
            if let Err(e) = tun.stop() {
                warn = Some(e);
            }
        }
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        warn
    }
}

fn qr_image_for(url: &str) -> Option<slint::Image> {
    use qrcodegen::{QrCode, QrCodeEcc};
    let qr = QrCode::encode_text(url, QrCodeEcc::Medium).ok()?;
    let size = qr.size();
    let scale: i32 = 10;
    let quiet: i32 = 2;
    let dim = (size + quiet * 2) * scale;
    let mut buf = vec![255u8; (dim * dim * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            if qr.get_module(x, y) {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = ((x + quiet) * scale + dx) as usize;
                        let py = ((y + quiet) * scale + dy) as usize;
                        let i = (py * dim as usize + px) * 4;
                        buf[i] = 15;
                        buf[i + 1] = 23;
                        buf[i + 2] = 42;
                        buf[i + 3] = 255;
                    }
                }
            }
        }
    }
    Some(slint::Image::from_rgba8(
        slint::SharedPixelBuffer::clone_from_slice(&buf, dim as u32, dim as u32),
    ))
}

fn fmt_ts() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn parse_tunnel_mode(label: &str) -> TunnelMode {
    if label.contains("Funnel") {
        TunnelMode::TailscaleFunnel
    } else if label.contains("Serve") {
        TunnelMode::TailscaleServe
    } else {
        TunnelMode::LocalOnly
    }
}

fn find_default_db_path() -> PathBuf {
    let cwd = PathBuf::from("school_assets.db");
    if cwd.exists() {
        return cwd;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let next = dir.join("school_assets.db");
            if next.exists() {
                return next;
            }
            if let Some(parent) = dir.parent().and_then(|p| p.parent()) {
                let root = parent.join("school_assets.db");
                if root.exists() {
                    return root;
                }
            }
        }
    }
    cwd
}

fn fmt_stats_line(db_path: &Path) -> Option<String> {
    let db = Db::open(db_path).ok()?;
    let s = db.stats().ok()?;
    let unchecked = s.by_status.get("미확인").copied().unwrap_or(0);
    let done = s.total.saturating_sub(unchecked);
    let pct = if s.total > 0 { done * 100 / s.total } else { 0 };
    let top_teachers = if s.by_teacher.is_empty() {
        String::new()
    } else {
        let joined: Vec<String> = s
            .by_teacher
            .iter()
            .take(3)
            .map(|t| format!("{}({}건)", t.teacher, t.assets_worked))
            .collect();
        format!(" · 교사: {}", joined.join(", "))
    };
    Some(format!(
        "전체 {}건 · 완료 {}건({}%) · 사진 {}장{top_teachers}",
        s.total, done, pct, s.photos
    ))
}

struct ModelDlState {
    ratio: f32,
    status: String,
    done: bool,
    finished_msg: String,
}

fn main() {
    let ui = MainWindow::new().unwrap();
    let default_db = find_default_db_path();
    ui.set_db_path(default_db.to_string_lossy().to_string().into());
    ui.set_ocr_status_text(batch::default_engine().status_note().into());

    if default_db.exists() {
        let ui_w = ui.as_weak();
        let dbp = default_db.clone();
        std::thread::spawn(move || {
            if let Some(line) = fmt_stats_line(&dbp) {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.set_stats_text(line.into());
                    }
                });
            }
        });
    } else {
        ui.set_stats_text(
            "DB 파일 없음 — 위에서 엑셀 파일을 선택해 'DB 동기화'를 실행하세요.".into(),
        );
    }

    let handle = Arc::new(Mutex::new(ServerHandle {
        shutdown: None,
        thread: None,
        tunnel: None,
    }));
    let active_db_path: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let dl_state = Arc::new(Mutex::new(ModelDlState {
        ratio: 0.0,
        status: String::new(),
        done: false,
        finished_msg: String::new(),
    }));
    let dl_cancel = Arc::new(AtomicBool::new(false));
    let log_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (log_tx, log_rx) = mpsc::channel::<String>();
    let log_rx = Arc::new(Mutex::new(log_rx));

    // 초기 Tailscale 상태 점검을 백그라운드 스레드에서 수행해 UI 시작을 막지 않는다.
    {
        let ui_w = ui.as_weak();
        std::thread::spawn(move || {
            let ts_info = netinfo::probe_tailscale();
            let summary = ts_info.summary();
            let running = ts_info.running;
            let funnel_enabled = ts_info.funnel_enabled;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    ui.set_tailscale_note(summary.into());
                    if !running {
                        ui.set_tunnel_mode("로컬/LAN 전용".into());
                    } else if funnel_enabled {
                        ui.set_tunnel_mode("Tailscale Funnel (외부 공개 HTTPS)".into());
                    } else {
                        ui.set_tunnel_mode("Tailscale Serve (내부 HTTPS)".into());
                    }
                }
            });
        });
    }

    let ui_w = ui.as_weak();
    ui.on_refresh_tailscale(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_tailscale_note("Tailscale 상태 점검 중…".into());
        let ui_w2 = ui.as_weak();
        std::thread::spawn(move || {
            let info = netinfo::probe_tailscale();
            let summary = info.summary();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w2.upgrade() {
                    ui.set_tailscale_note(summary.into());
                    ui.set_busy(false);
                }
            });
        });
    });

    let ui_w = ui.as_weak();
    ui.on_browse_db(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = rfd::FileDialog::new()
            .set_title("school_assets.db 선택")
            .add_filter("SQLite DB", &["db"])
            .pick_file()
        {
            ui.set_db_path(p.to_string_lossy().to_string().into());
            let ui_s = ui.as_weak();
            std::thread::spawn(move || {
                if let Some(line) = fmt_stats_line(&p) {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_s.upgrade() {
                            ui.set_stats_text(line.into());
                        }
                    });
                }
            });
        }
    });

    let ui_w = ui.as_weak();
    ui.on_browse_xlsx(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if let Some(p) = rfd::FileDialog::new()
            .set_title("물품보유현황.xlsx 선택")
            .add_filter("Excel", &["xlsx", "xls"])
            .pick_file()
        {
            ui.set_xlsx_path(p.to_string_lossy().to_string().into());
        }
    });

    // 엑셀 병합 동기화 (백그라운드 스레드 실행으로 UI 프리징 방지)
    let tx_sync = log_tx.clone();
    let ui_w = ui.as_weak();
    ui.on_sync_xlsx(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_running() || ui.get_busy() {
            return;
        }
        let db_str = ui.get_db_path().to_string();
        let db_trimmed = db_str.trim().to_string();
        if db_trimmed.is_empty() {
            let _ = tx_sync.send("[오류] DB 파일 경로를 입력하세요.".into());
            ui.set_status_text("DB 파일 경로 오류 — 로그를 확인하세요.".into());
            return;
        }
        let xlsx_str = ui.get_xlsx_path().to_string();
        let xlsx_trimmed = xlsx_str.trim().to_string();
        if xlsx_trimmed.is_empty() {
            let _ = tx_sync.send("[오류] 엑셀 파일을 먼저 선택하세요.".into());
            ui.set_status_text("엑셀 파일을 먼저 선택하세요.".into());
            return;
        }
        let db_path = PathBuf::from(db_trimmed);
        let xlsx_path = PathBuf::from(xlsx_trimmed);
        ui.set_busy(true);
        ui.set_status_text("엑셀 파일을 DB로 동기화하는 중…".into());

        let tx_bg = tx_sync.clone();
        let ui_bg = ui.as_weak();
        std::thread::spawn(move || {
            let res = (|| -> Result<(school_core::model::SyncReport, Option<String>), String> {
                let db = Db::open(&db_path).map_err(|e| e.to_string())?;
                let rep = xlsx::sync_xlsx(&db, &xlsx_path).map_err(|e| e.to_string())?;
                let stats_line = fmt_stats_line(&db_path);
                Ok((rep, stats_line))
            })();
            match res {
                Ok((rep, stats_line)) => {
                    let org_disp = if rep.org.is_empty() {
                        "미탐지"
                    } else {
                        rep.org.as_str()
                    };
                    let _ = tx_bg.send(format!(
                        "[엑셀동기화] {} → {} (신규 {} / 갱신 {} / 제외 {} / 전체 {}건 / 기관: {})",
                        xlsx_path.display(),
                        db_path.display(),
                        rep.inserted,
                        rep.updated,
                        rep.excluded,
                        rep.total_rows,
                        org_disp
                    ));
                    let status_line = format!(
                        "엑셀 동기화 완료 — 신규 {} · 갱신 {} · 제외 {} (전체 {}건)",
                        rep.inserted, rep.updated, rep.excluded, rep.total_rows
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_bg.upgrade() {
                            ui.set_busy(false);
                            ui.set_status_text(status_line.into());
                            if let Some(line) = stats_line {
                                ui.set_stats_text(line.into());
                            }
                        }
                    });
                }
                Err(e) => {
                    let _ = tx_bg.send(format!("[오류] 엑셀 동기화 실패: {e}"));
                    let status_line = format!("엑셀 동기화 실패: {e}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_bg.upgrade() {
                            ui.set_busy(false);
                            ui.set_status_text(status_line.into());
                        }
                    });
                }
            }
        });
    });

    let tx_ocr = log_tx.clone();
    let ui_w = ui.as_weak();
    ui.on_ocr_mode_changed(move |val: SharedString| {
        let mode = OcrMode::from_label(val.as_str());
        batch::set_ocr_mode(mode);
        let note = batch::default_engine().status_note();
        if let Some(ui) = ui_w.upgrade() {
            ui.set_ocr_status_text(note.into());
        }
        let _ = tx_ocr.send(format!("[OCR 모드] {} 으로 전환했습니다.", mode.label()));
    });

    let dl_s = dl_state.clone();
    let dl_c = dl_cancel.clone();
    let tx_dl = log_tx.clone();
    let ui_w = ui.as_weak();
    ui.on_download_models(move |scope_str: SharedString| {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_model_downloading() {
            return;
        }
        let scope = if scope_str.as_str() == "required" {
            DownloadScope::RequiredOnly
        } else {
            DownloadScope::HighAccuracyOcr
        };
        let dir = resolve_models_dir();
        dl_c.store(false, Ordering::SeqCst);
        {
            let mut s = dl_s.lock().unwrap_or_else(|e| e.into_inner());
            s.ratio = 0.0;
            s.status = "다운로드 준비 중…".into();
            s.done = false;
            s.finished_msg.clear();
        }
        ui.set_model_downloading(true);
        ui.set_model_dl_progress(0.0);
        ui.set_model_dl_status("다운로드 시작…".into());
        let _ = tx_dl.send(format!("[모델] 다운로드 시작 ({})", dir.display()));
        let dl_bg = dl_s.clone();
        let dc_bg = dl_c.clone();
        std::thread::spawn(move || {
            let res = download_missing_models(&dir, scope, &dc_bg, |pr| {
                let mut s = dl_bg.lock().unwrap_or_else(|e| e.into_inner());
                s.ratio = pr.overall_ratio;
                s.status = pr.message;
            });
            let mut s = dl_bg.lock().unwrap_or_else(|e| e.into_inner());
            s.ratio = 1.0;
            s.done = true;
            s.finished_msg = match res {
                Ok(rep) if rep.cancelled => "다운로드 취소됨".into(),
                Ok(rep) => format!(
                    "완료: 신규 {}개 · 건너뜀 {}개 · 실패 {}개",
                    rep.downloaded.len(),
                    rep.skipped.len(),
                    rep.failed.len()
                ),
                Err(e) => format!("다운로드 실패: {e}"),
            };
            s.status = s.finished_msg.clone();
        });
    });

    let dl_c = dl_cancel.clone();
    ui.on_cancel_model_download(move || {
        dl_c.store(true, Ordering::SeqCst);
    });

    let handle_start = handle.clone();
    let adb_start = active_db_path.clone();
    let tx_start = log_tx.clone();
    let ui_w = ui.as_weak();
    ui.on_start_server(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_running() || ui.get_busy() {
            return;
        }
        let db_path = PathBuf::from(ui.get_db_path().to_string());
        let port: u16 = match ui.get_port_text().to_string().trim().parse() {
            Ok(p) if p > 0 => p,
            _ => {
                let _ = tx_start.send("[오류] 올바른 포트 번호(1~65535)를 입력하세요.".into());
                ui.set_status_text("포트 번호 오류 — 로그를 확인하세요.".into());
                return;
            }
        };
        let tunnel_mode = parse_tunnel_mode(ui.get_tunnel_mode().as_str());
        let mut pin = ui.get_pin_text().to_string().trim().to_string();
        if tunnel_mode == TunnelMode::TailscaleFunnel && pin.is_empty() {
            pin = netinfo::generate_random_pin();
            ui.set_pin_text(pin.clone().into());
            let _ = tx_start.send(format!(
                "[보안] Funnel 외부 공개용 6자리 PIN 자동 생성: {pin}"
            ));
        }

        ui.set_busy(true);
        ui.set_status_text("DB 확인 및 서버/터널 시작 중…".into());

        let handle_bg = handle_start.clone();
        let adb_bg = adb_start.clone();
        let tx_bg = tx_start.clone();
        let ui_bg = ui.as_weak();
        std::thread::spawn(move || {
            let db_existed = db_path.exists();
            let db = match Db::open(&db_path) {
                Ok(db) => db,
                Err(e) => {
                    let _ = tx_bg.send(format!("[오류] DB 열기 실패: {e}"));
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_bg.upgrade() {
                            ui.set_busy(false);
                            ui.set_status_text("DB 열기 실패 — 로그를 확인하세요.".into());
                        }
                    });
                    return;
                }
            };

            let (total, photos) = db
                .stats()
                .map(|s| (s.total, s.photos))
                .unwrap_or((0, 0));
            if !db_existed || total == 0 {
                let _ = tx_bg.send(format!(
                    "[경고] {} 에 물품이 0건입니다. 먼저 위 '엑셀 → DB 동기화'로 엑셀 대장을 동기화하세요.",
                    db_path.display()
                ));
            }
            let stats_note = format!(
                "전체 {}건 · 사진 {}장 (DB: {})",
                total,
                photos,
                db_path.display()
            );

            // Tailscale Serve/Funnel 모드에서는 127.0.0.1 로컬에만 바인딩하여 LAN 직접 접속을 차단한다.
            let bind_ip = if tunnel_mode == TunnelMode::LocalOnly {
                [0, 0, 0, 0]
            } else {
                [127, 0, 0, 1]
            };
            let bind_label = if tunnel_mode == TunnelMode::LocalOnly {
                format!("0.0.0.0:{port}")
            } else {
                format!("127.0.0.1:{port} (Tailscale 전용)")
            };
            if tunnel_mode == TunnelMode::LocalOnly && pin.is_empty() {
                let _ = tx_bg.send(
                    "[보안 경고] 로컬/LAN 모드에서 PIN이 미설정입니다. 같은 네트워크 기기 누구나 접속할 수 있습니다."
                        .into(),
                );
            }
            let addr = std::net::SocketAddr::from((bind_ip, port));
            let std_listener = match std::net::TcpListener::bind(addr) {
                Ok(l) => l,
                Err(e) => {
                    let _ = tx_bg.send(format!("[오류] 포트 {port} 바인딩 실패: {e}"));
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_bg.upgrade() {
                            ui.set_busy(false);
                            ui.set_status_text(
                                format!("포트 {port} 사용 중 — 다른 포트를 지정하세요.").into(),
                            );
                        }
                    });
                    return;
                }
            };

            let tunnel = match TailscaleTunnel::start(tunnel_mode, port) {
                Ok(t) => t,
                Err(e) => {
                    let _ = tx_bg.send(format!("[터널 오류] {e}"));
                    let e_msg = format!("터널 시작 실패: {e}");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_bg.upgrade() {
                            ui.set_busy(false);
                            ui.set_status_text(e_msg.into());
                        }
                    });
                    return;
                }
            };

            let state = AppState::new(db, Some(tx_bg.clone()));
            state.set_pin(&pin);
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let err_tx = tx_bg.clone();
            let ui_srv_exit = ui_bg.clone();
            let handle_srv_exit = handle_bg.clone();
            let thread = std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = err_tx.send(format!("[오류] 런타임 생성 실패: {e}"));
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_srv_exit.upgrade() {
                                ui.set_running(false);
                                ui.set_status_text("런타임 생성 실패로 서버 종료".into());
                            }
                        });
                        return;
                    }
                };
                let srv_res = rt.block_on(async move {
                    school_web::serve_with_std_listener(state, std_listener, async move {
                        let _ = rx.await;
                    })
                    .await
                });
                if let Err(e) = srv_res {
                    let _ = err_tx.send(format!("[오류] 웹 서버 비정상 종료: {e}"));
                    if let Ok(mut h) = handle_srv_exit.lock() {
                        if let Some(mut tun) = h.tunnel.take() {
                            let _ = tun.stop();
                        }
                        h.shutdown = None;
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_srv_exit.upgrade() {
                            ui.set_running(false);
                            ui.set_status_text("웹 서버 비정상 종료 — 로그를 확인하세요.".into());
                        }
                    });
                }
            });

            let tunnel_url = tunnel.as_ref().map(|t| t.public_url.clone());
            {
                let mut h = handle_bg.lock().unwrap_or_else(|e| e.into_inner());
                h.shutdown = Some(tx);
                h.thread = Some(thread);
                h.tunnel = tunnel;
            }

            let urls = netinfo::connect_urls(port, tunnel_mode);
            let primary = tunnel_url
                .clone()
                .or_else(|| urls.first().cloned())
                .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
            let pin_note = if pin.is_empty() {
                "PIN: 미설정".to_string()
            } else if tunnel_mode == TunnelMode::TailscaleFunnel {
                format!("외부 접속 PIN: {pin} (현장 스마트폰에 입력)")
            } else {
                "PIN: 설정됨".to_string()
            };
            let url_note = format!("접속 주소 후보:\n{}\n\n{pin_note}", urls.join("\n"));
            let status_line = format!("서버 실행 중 — {bind_label} ({})", tunnel_mode.label());
            let db_disp = db_path.to_string_lossy().to_string();
            *adb_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(db_path.clone());
            let _ = tx_bg.send(format!(
                "[서버시작] {bind_label}, {}, {primary}",
                tunnel_mode.label()
            ));

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_bg.upgrade() {
                    ui.set_busy(false);
                    ui.set_running(true);
                    ui.set_status_text(status_line.into());
                    ui.set_stats_text(stats_note.into());
                    ui.set_url_text(primary.clone().into());
                    ui.set_url_note(url_note.into());
                    if let Some(img) = qr_image_for(&primary) {
                        ui.set_qr_image(img);
                    }
                    ui.set_db_path(db_disp.into());
                }
            });
        });
    });

    let handle_stop = handle.clone();
    let tx_stop = log_tx.clone();
    let ui_w = ui.as_weak();
    ui.on_stop_server(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_status_text("서버 및 터널 종료 중…".into());
        let h_bg = handle_stop.clone();
        let tx_bg = tx_stop.clone();
        let ui_bg = ui.as_weak();
        std::thread::spawn(move || {
            let warn = {
                let mut h = h_bg.lock().unwrap_or_else(|e| e.into_inner());
                h.stop_all()
            };
            if let Some(w) = warn {
                let _ = tx_bg.send(format!("[터널 종료 경고] {w}"));
            }
            let _ = tx_bg.send("[서버중지] 웹 서버와 Tailscale 터널을 종료했습니다.".into());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_bg.upgrade() {
                    ui.set_busy(false);
                    ui.set_running(false);
                    ui.set_status_text("서버 및 터널이 중지되어 있습니다.".into());
                }
            });
        });
    });

    // 로그 채널 + 모델 다운로드 + 5초 주기 실시간 통계 갱신 타이머
    let timer = Timer::default();
    let log_rx_t = log_rx.clone();
    let log_lines_t = log_lines.clone();
    let dl_t = dl_state.clone();
    let tx_t = log_tx.clone();
    let adb_t = active_db_path.clone();
    let stats_refreshing = Arc::new(AtomicBool::new(false));
    let mut tick_count: u32 = 0;
    let ui_w = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_model_downloading() {
            let (ratio, status, done, fin) = {
                let s = dl_t.lock().unwrap_or_else(|e| e.into_inner());
                (s.ratio, s.status.clone(), s.done, s.finished_msg.clone())
            };
            ui.set_model_dl_progress(ratio);
            ui.set_model_dl_status(status.into());
            if done {
                ui.set_model_downloading(false);
                ui.set_ocr_status_text(batch::default_engine().status_note().into());
                let _ = tx_t.send(format!("[모델] {fin}"));
            }
        }
        tick_count = tick_count.wrapping_add(1);
        if ui.get_running() && tick_count % 20 == 0 && !stats_refreshing.load(Ordering::Relaxed) {
            if let Some(dbp) = adb_t.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                stats_refreshing.store(true, Ordering::Relaxed);
                let flag = stats_refreshing.clone();
                let ui_s = ui.as_weak();
                std::thread::spawn(move || {
                    if let Some(line) = fmt_stats_line(&dbp) {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_s.upgrade() {
                                ui.set_stats_text(line.into());
                            }
                        });
                    }
                    flag.store(false, Ordering::Relaxed);
                });
            }
        }
        let fresh: Vec<String> = {
            let rx = log_rx_t.lock().unwrap_or_else(|e| e.into_inner());
            let mut v = Vec::new();
            while let Ok(m) = rx.try_recv() {
                v.push(m);
            }
            v
        };
        if !fresh.is_empty() {
            let mut lines = log_lines_t.lock().unwrap_or_else(|e| e.into_inner());
            for m in fresh {
                lines.push(format!("[{}] {}", fmt_ts(), m));
            }
            if lines.len() > 200 {
                let excess = lines.len() - 200;
                lines.drain(0..excess);
            }
            let model: Vec<StandardListViewItem> = lines
                .iter()
                .rev()
                .map(|t| StandardListViewItem::from(t.as_str()))
                .collect();
            ui.set_logs(ModelRc::new(VecModel::from(model)));
        }
    });

    ui.run().unwrap();

    // 창 종료 시 서버와 Tailscale 터널을 안전하게 정리한다.
    let _ = handle.lock().unwrap_or_else(|e| e.into_inner()).stop_all();
}
