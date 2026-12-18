//! mDNS 需要網卡支援多播；CI 或容器內可能無法使用，因此預設略過。
//! 在一般電腦上執行：`cargo test -p cast-core --test discovery -- --ignored`

use std::time::Duration;

use cast_core::discovery::{Advertiser, Browser, DiscoveryEvent};
use cast_protocol::discovery::DeviceTxt;

#[tokio::test]
#[ignore = "needs a multicast-capable network interface"]
async fn browser_finds_advertiser() {
    let id = uuid::Uuid::new_v4().to_string();
    let txt = DeviceTxt {
        id: id.clone(),
        name: "測試電視".into(),
        ver: 1,
        codecs: vec!["h264".into(), "aac".into()],
        max_res: "1920x1080@60".into(),
    };
    let _ad = Advertiser::start(&txt, 45678).unwrap();
    let (_browser, mut rx) = Browser::start(None).unwrap();
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = rx.recv().await {
            if let DiscoveryEvent::Found(d) = ev {
                if d.txt.id == id {
                    return d;
                }
            }
        }
        panic!("browser stopped");
    })
    .await
    .expect("device not found within 10s");
    assert_eq!(found.txt, txt);
    assert_eq!(found.port, 45678);
    assert!(!found.addresses.is_empty());
}
