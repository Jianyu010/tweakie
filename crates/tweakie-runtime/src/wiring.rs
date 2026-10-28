//! The composition root: builds the concrete L1/L2 pieces and injects them into L3. Mostly not
//! built yet (#53); the app binary still wires the driver and the provider itself, with
//! [`system_proxy`] handing the driver's proxy to the provider.

use tweakie_agent_bridge::api::ProxySettings;
use tweakie_driver::{DriverError, OsDriver, SystemProxy};

/// The OS proxy as the agent providers take it, read fresh on each call so a provider rebuilt
/// after a network change gets the new one. On an error the caller passes no proxy (the CLI then
/// uses only the proxy variables of its environment) and should say why: an
/// [`DriverError::Unsupported`] is expected on a platform without it, anything else is worth a
/// log line.
pub fn system_proxy(driver: &dyn OsDriver) -> Result<ProxySettings, DriverError> {
    driver.system_proxy().map(convert)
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
    fn unsupported_driver_reports_unsupported() {
        assert!(matches!(
            system_proxy(&UnsupportedDriver),
            Err(DriverError::Unsupported { .. })
        ));
    }
}
