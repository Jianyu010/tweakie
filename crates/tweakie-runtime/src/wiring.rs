//! The composition root: builds the concrete L1/L2 pieces and injects them into L3. Mostly not
//! built yet (#53); the app binary still wires the driver and the provider itself, with
//! [`system_proxy`] handing the driver's proxy to the provider.

use tweakie_agent_bridge::api::ProxySettings;
use tweakie_driver::{OsDriver, SystemProxy};

/// The OS proxy as the agent providers take it, read fresh on each call so a provider rebuilt
/// after a network change gets the new one. A driver that cannot read it gives no proxy: the CLI
/// then uses only the proxy variables of its environment.
pub fn system_proxy(driver: &dyn OsDriver) -> ProxySettings {
    driver.system_proxy().map(convert).unwrap_or_default()
}

fn convert(proxy: SystemProxy) -> ProxySettings {
    ProxySettings {
        https: proxy.https.map(|s| (s.host, s.port)),
        http: proxy.http.map(|s| (s.host, s.port)),
    }
}

#[cfg(test)]
mod tests {
    use tweakie_driver::{ProxyServer, UnsupportedDriver};

    use super::*;

    #[test]
    fn converts_both_servers() {
        let settings = convert(SystemProxy {
            https: Some(ProxyServer {
                host: "127.0.0.1".into(),
                port: 7897,
            }),
            http: None,
        });
        assert_eq!(settings.https, Some(("127.0.0.1".into(), 7897)));
        assert_eq!(settings.http, None);
        assert_eq!(settings.url().as_deref(), Some("http://127.0.0.1:7897"));
    }

    #[test]
    fn unsupported_driver_gives_no_proxy() {
        assert_eq!(system_proxy(&UnsupportedDriver), ProxySettings::default());
    }
}
