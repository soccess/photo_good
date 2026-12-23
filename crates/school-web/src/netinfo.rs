//! 로컬/LAN 접속 주소 탐지.

use std::net::UdpSocket;

/// 기본 게이트웨이로 향하는 UDP 소켓의 로컬 주소 = LAN IP
pub fn lan_ipv4() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    sock.local_addr().ok().map(|a| a.ip().to_string())
}

/// 표시용 로컬/LAN HTTP 접속 URL 후보 목록.
pub fn connect_urls(port: u16) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(ip) = lan_ipv4() {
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
    fn connect_urls_returns_http_local_and_lan_only() {
        let urls = connect_urls(8080);
        assert!(urls.iter().all(|u| u.starts_with("http://")), "{urls:?}");
        assert!(urls.iter().any(|u| u == "http://127.0.0.1:8080"));
    }
}
