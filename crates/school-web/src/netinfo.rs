//! 접속 주소 탐지 및 Tailscale Serve / Funnel 터널 제어.
//!
//! - `TailscaleServe`: 같은 Tailnet 기기에서만 HTTPS(`https://<host>.<tailnet>.ts.net`) 접속.
//! - `TailscaleFunnel`: Tailscale 계정이 없는 외부 스마트폰/브라우저에서도 HTTPS로 직접 접속
//!   (`tailscale funnel --bg --yes --https=443 http://127.0.0.1:<port>`).
//!   외부 공개이므로 서버 측에서 PIN 인증을 강제한다.

use std::net::UdpSocket;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn ts_cmd() -> Command {
    let mut cmd = Command::new("tailscale");
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 서버 외부 노출 방식.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelMode {
    /// 로컬/LAN 전용 (터널 미사용)
    LocalOnly,
    /// Tailscale Serve (같은 Tailnet 내부 기기 전용 HTTPS)
    TailscaleServe,
    /// Tailscale Funnel (외부 인터넷 공개 HTTPS — PIN 필수)
    TailscaleFunnel,
}

impl TunnelMode {
    pub fn label(&self) -> &'static str {
        match self {
            TunnelMode::LocalOnly => "로컬/LAN 전용",
            TunnelMode::TailscaleServe => "Tailscale Serve (Tailnet 내부 HTTPS)",
            TunnelMode::TailscaleFunnel => "Tailscale Funnel (외부 공개 HTTPS)",
        }
    }
}

/// 로컬 PC의 Tailscale 설치·로그인·Funnel 권한 진단 정보.
#[derive(Debug, Clone, Default)]
pub struct TailscaleInfo {
    pub installed: bool,
    pub running: bool,
    pub dns_name: Option<String>,
    pub ipv4: Option<String>,
    pub https_enabled: bool,
    pub funnel_enabled: bool,
}

impl TailscaleInfo {
    pub fn https_url(&self) -> Option<String> {
        self.dns_name.as_ref().map(|d| format!("https://{d}"))
    }

    pub fn summary(&self) -> String {
        if !self.installed {
            return "Tailscale 미설치 (로컬/LAN 접속만 가능)".into();
        }
        if !self.running {
            return "Tailscale 설치됨 — 로그인 또는 서비스 시작 필요".into();
        }
        let dns = self.dns_name.as_deref().unwrap_or("(DNS 미확인)");
        let https = if self.https_enabled {
            "HTTPS 가능"
        } else {
            "HTTPS 비활성(Admin Console 설정 필요)"
        };
        let funnel = if self.funnel_enabled {
            "Funnel 가능"
        } else {
            "Funnel 비활성(관리 콘솔 설정 필요)"
        };
        format!("Tailscale 연결됨 ({dns} · {https} · {funnel})")
    }
}

/// `tailscale status --json` 출력에서 상태·DNS·Funnel 권한을 파싱한다.
pub fn parse_tailscale_status(raw: &[u8]) -> Option<TailscaleInfo> {
    let v = serde_json::from_slice::<serde_json::Value>(raw).ok()?;
    let mut info = TailscaleInfo {
        installed: true,
        running: v
            .get("BackendState")
            .and_then(|s| s.as_str())
            .map(|s| s == "Running")
            .unwrap_or(false),
        ..Default::default()
    };
    if let Some(ips) = v.get("TailscaleIPs").and_then(|a| a.as_array()) {
        for ip in ips {
            if let Some(s) = ip.as_str() {
                if s.contains('.') {
                    info.ipv4 = Some(s.to_string());
                    break;
                }
            }
        }
    }
    if let Some(self_obj) = v.get("Self") {
        info.dns_name = self_obj
            .get("DNSName")
            .and_then(|s| s.as_str())
            .map(|s| s.trim_end_matches('.').to_string())
            .filter(|s| !s.is_empty());

        let has_cap = |name: &str| -> bool {
            let in_map = self_obj
                .get("CapMap")
                .and_then(|m| m.as_object())
                .map(|m| m.contains_key(name))
                .unwrap_or(false);
            let in_arr = self_obj
                .get("Capabilities")
                .and_then(|a| a.as_array())
                .map(|a| a.iter().any(|x| x.as_str() == Some(name)))
                .unwrap_or(false);
            in_map || in_arr
        };
        info.https_enabled = has_cap("https");
        info.funnel_enabled = has_cap("funnel");
    }
    Some(info)
}

/// `tailscale status --json`으로 상태·DNS·Funnel 권한을 한 번에 점검한다.
pub fn probe_tailscale() -> TailscaleInfo {
    let Ok(out) = ts_cmd().args(["status", "--json"]).output() else {
        return TailscaleInfo::default();
    };
    let installed_only = TailscaleInfo {
        installed: true,
        ..Default::default()
    };
    if !out.status.success() {
        return installed_only;
    }
    parse_tailscale_status(&out.stdout).unwrap_or(installed_only)
}

/// 실행 중인 Tailscale Serve / Funnel 터널 핸들.
/// Drop 시 자동으로 HTTPS 핸들러를 내려서 앱 종료 후 포트가 열린 채 방치되지 않도록 한다.
pub struct TailscaleTunnel {
    pub mode: TunnelMode,
    pub public_url: String,
    pub port: u16,
    active: bool,
}

impl TailscaleTunnel {
    /// 지정한 모드로 로컬 `port`에 대한 Tailscale 터널을 연다.
    pub fn start(mode: TunnelMode, port: u16) -> Result<Option<Self>, String> {
        if mode == TunnelMode::LocalOnly {
            return Ok(None);
        }
        let info = probe_tailscale();
        if !info.installed {
            return Err(
                "Tailscale CLI(tailscale)를 찾을 수 없습니다. Tailscale을 설치하고 로그인하세요."
                    .into(),
            );
        }
        if !info.running {
            return Err("Tailscale이 연결되어 있지 않습니다. 먼저 Tailscale에 로그인하세요.".into());
        }
        let dns = info.dns_name.clone().ok_or_else(|| {
            "Tailscale MagicDNS 이름을 확인하지 못했습니다. Admin Console에서 MagicDNS를 켜세요."
                .to_string()
        })?;
        if !info.https_enabled {
            return Err(
                "Tailscale HTTPS 인증서가 비활성입니다. Tailscale Admin Console → DNS → HTTPS Certificates를 켜세요."
                    .into(),
            );
        }
        if mode == TunnelMode::TailscaleFunnel && !info.funnel_enabled {
            return Err(
                "이 기기/계정에 Tailscale Funnel 권한이 없습니다. Tailscale Admin Console에서 Funnel을 활성화하세요."
                    .into(),
            );
        }

        let subcmd = match mode {
            TunnelMode::TailscaleFunnel => "funnel",
            TunnelMode::TailscaleServe => "serve",
            TunnelMode::LocalOnly => unreachable!(),
        };
        let target = format!("http://127.0.0.1:{port}");
        let out = ts_cmd()
            .args([subcmd, "--bg", "--yes", "--https=443", &target])
            .output()
            .map_err(|e| format!("tailscale {subcmd} 실행 실패: {e}"))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!("tailscale {subcmd} 설정 실패: {detail}"));
        }

        Ok(Some(TailscaleTunnel {
            mode,
            public_url: format!("https://{dns}"),
            port,
            active: true,
        }))
    }

    /// 열었던 HTTPS 443 터널 핸들러를 안전하게 해제한다.
    pub fn stop(&mut self) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let subcmd = match self.mode {
            TunnelMode::TailscaleFunnel => "funnel",
            TunnelMode::TailscaleServe => "serve",
            TunnelMode::LocalOnly => return Ok(()),
        };
        let out = ts_cmd()
            .args([subcmd, "--https=443", "off"])
            .output()
            .map_err(|e| format!("tailscale {subcmd} 종료 실패: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!("tailscale {subcmd} --https=443 off 실패: {detail}"));
        }
        Ok(())
    }
}

impl Drop for TailscaleTunnel {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Funnel 활성화 시 PIN이 비어있을 때 자동 생성할 6자리 숫자 PIN.
pub fn generate_random_pin() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h.write_u128(nanos);
    h.write_u32(std::process::id());
    let val = h.finish() % 900_000 + 100_000;
    format!("{val:06}")
}

/// `tailscale ip -4` 첫 줄 (없으면 None)
pub fn tailscale_ipv4() -> Option<String> {
    let out = ts_cmd().args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `tailscale status --json`의 Self.DNSName (예: pc이름.테일넷.ts.net)
pub fn tailscale_dns_name() -> Option<String> {
    probe_tailscale().dns_name
}

/// 기본 게이트웨이로 향하는 UDP 소켓의 로컬 주소 = LAN IP
pub fn lan_ipv4() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    sock.local_addr().ok().map(|a| a.ip().to_string())
}

/// 표시용 접속 URL 후보 목록.
/// - `TailscaleServe` / `TailscaleFunnel`: Tailscale HTTPS 주소 우선 + 루프백 (127.0.0.1 바인딩 기준)
/// - `LocalOnly`: 실제 LAN/로컬 HTTP 주소만 반환
pub fn connect_urls(port: u16, mode: TunnelMode) -> Vec<String> {
    let mut urls = Vec::new();
    if mode != TunnelMode::LocalOnly {
        let info = probe_tailscale();
        if let Some(url) = info.https_url() {
            urls.push(url);
        }
    } else if let Some(ip) = lan_ipv4() {
        if ip != "127.0.0.1" {
            urls.push(format!("http://{ip}:{port}"));
        }
    }
    urls.push(format!("http://127.0.0.1:{port}"));
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_pin_is_six_digits() {
        let p = generate_random_pin();
        assert_eq!(p.len(), 6);
        assert!(p.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn local_only_excludes_tailscale_https_url() {
        let urls = connect_urls(8080, TunnelMode::LocalOnly);
        assert!(urls.iter().all(|u| !u.starts_with("https://")), "{urls:?}");
        assert!(urls.iter().any(|u| u == "http://127.0.0.1:8080"));
    }

    #[test]
    fn parse_tailscale_status_reads_dns_and_funnel_caps() {
        let sample = br#"{
            "BackendState": "Running",
            "TailscaleIPs": ["100.72.116.52", "fd7a:115c:a1e0::1"],
            "Self": {
                "DNSName": "host.example.ts.net.",
                "Capabilities": ["https", "funnel"],
                "CapMap": { "https": null, "funnel": null }
            }
        }"#;
        let info = parse_tailscale_status(sample).expect("parse ok");
        assert!(info.installed);
        assert!(info.running);
        assert_eq!(info.ipv4.as_deref(), Some("100.72.116.52"));
        assert_eq!(info.dns_name.as_deref(), Some("host.example.ts.net"));
        assert_eq!(
            info.https_url().as_deref(),
            Some("https://host.example.ts.net")
        );
        assert!(info.https_enabled);
        assert!(info.funnel_enabled);
    }
}
