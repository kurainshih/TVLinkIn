//! 網路小工具。

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// 找出本機要連到 `peer` 時會使用的區網 IP。
///
/// 發送端把影片 URL 推給電視時，URL 必須用電視連得到的那張網卡位址。
/// 這裡用 UDP `connect` 讓作業系統選路由（不會真的送出封包）。
pub fn local_ip_for(peer: IpAddr) -> io::Result<IpAddr> {
    let bind: SocketAddr = match peer {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let sock = UdpSocket::bind(bind)?;
    sock.connect((peer, 9))?;
    Ok(sock.local_addr()?.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_routes_to_loopback() {
        let ip = local_ip_for(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert!(ip.is_loopback());
    }
}
