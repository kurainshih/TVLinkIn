//! mDNS / DNS-SD 區域網路探索（規格書 3.1）。
//!
//! - 接收端（電視）用 [`Advertiser`] 廣播 `_lancast._tcp.local.`。
//! - 發送端用 [`Browser`] 掃描，透過 [`DiscoveryEvent`] 取得設備清單變化。

use std::collections::HashMap;
use std::net::IpAddr;

use cast_protocol::discovery::{DeviceTxt, SERVICE_TYPE};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("mDNS error: {0}")]
    Mdns(#[from] mdns_sd::Error),
}

/// 掃描到的接收端設備。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    /// mDNS 完整服務名稱，設備消失時用它比對。
    pub fullname: String,
    pub txt: DeviceTxt,
    pub addresses: Vec<IpAddr>,
    /// 控制通道 TCP 埠。
    pub port: u16,
}

impl DiscoveredDevice {
    /// 優先使用 IPv4 位址（家用路由器對 IPv6 link-local 支援不一）。
    pub fn preferred_addr(&self) -> Option<IpAddr> {
        self.addresses
            .iter()
            .find(|a| a.is_ipv4())
            .or_else(|| self.addresses.first())
            .copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    Found(DiscoveredDevice),
    Lost { fullname: String },
}

/// 接收端的 mDNS 廣播。Drop 時自動取消註冊。
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    /// 在所有網卡上廣播本機服務，`port` 為控制通道的 TCP 埠。
    pub fn start(txt: &DeviceTxt, port: u16) -> Result<Self, DiscoveryError> {
        let daemon = ServiceDaemon::new()?;
        // 實例名稱用設備 ID 確保唯一；顯示名稱放在 TXT `name`。
        let host = format!("tvlinkin-{}.local.", short_id(&txt.id));
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &txt.id,
            &host,
            "",
            port,
            txt.to_properties().as_slice(),
        )?
        .enable_addr_auto();
        let fullname = info.get_fullname().to_string();
        daemon.register(info)?;
        Ok(Self { daemon, fullname })
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// 發送端的 mDNS 掃描器。Drop 時停止掃描。
pub struct Browser {
    daemon: ServiceDaemon,
}

impl Browser {
    /// 開始掃描，回傳掃描器與事件接收端。
    ///
    /// `exclude_id` 可排除自己（同一台機器同時是發送端與接收端時）。
    pub fn start(
        exclude_id: Option<String>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DiscoveryEvent>), DiscoveryError> {
        let daemon = ServiceDaemon::new()?;
        let rx = daemon.browse(SERVICE_TYPE)?;
        let (tx, out) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("lancast-mdns-browse".into())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    let mapped = match event {
                        ServiceEvent::ServiceResolved(info) => {
                            let props: HashMap<String, String> = info
                                .get_properties()
                                .iter()
                                .map(|p| (p.key().to_string(), p.val_str().to_string()))
                                .collect();
                            let Some(txt) = DeviceTxt::from_properties(&props) else {
                                continue;
                            };
                            if exclude_id.as_deref() == Some(txt.id.as_str()) {
                                continue;
                            }
                            let mut addresses: Vec<IpAddr> = info
                                .get_addresses()
                                .iter()
                                .map(|a| a.to_ip_addr())
                                .collect();
                            addresses.sort();
                            DiscoveryEvent::Found(DiscoveredDevice {
                                fullname: info.fullname.clone(),
                                txt,
                                addresses,
                                port: info.get_port(),
                            })
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            DiscoveryEvent::Lost { fullname }
                        }
                        ServiceEvent::SearchStopped(_) => break,
                        _ => continue,
                    };
                    if tx.send(mapped).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn mdns browse thread");
        Ok((Self { daemon }, out))
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        let _ = self.daemon.shutdown();
    }
}

fn short_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_addr_picks_ipv4() {
        let d = DiscoveredDevice {
            fullname: "x".into(),
            txt: DeviceTxt {
                id: "x".into(),
                name: "x".into(),
                ver: 1,
                codecs: vec![],
                max_res: String::new(),
            },
            addresses: vec!["fe80::1".parse().unwrap(), "192.168.1.5".parse().unwrap()],
            port: 1,
        };
        assert_eq!(d.preferred_addr(), Some("192.168.1.5".parse().unwrap()));
    }

    #[test]
    fn short_id_is_hostname_safe() {
        assert_eq!(short_id("12ab-34cd-56ef"), "12ab34cd");
    }
}
