//! The system HTTP(S) proxy from CFNetwork: the dictionary `scutil --proxy` prints, read with
//! `CFNetworkCopySystemProxySettings` (as the Swift v0 did). Only manual proxies are read; a
//! proxy auto-config (PAC) URL or auto-discovery would need a per-request lookup and is not
//! followed: with no manual proxy it is reported as an error, so the caller can say why.

use std::ptr::NonNull;

use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use tweakie_driver::{DriverError, ProxyServer, Result, SystemProxy};

#[link(name = "CFNetwork", kind = "framework")]
unsafe extern "C" {
    fn CFNetworkCopySystemProxySettings() -> Option<NonNull<CFDictionary>>;
}

/// One value of the proxy dictionary, as far as parsing needs it.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Number(i64),
    Text(String),
}

pub(crate) fn system_proxy() -> Result<SystemProxy> {
    // SAFETY: the function has no preconditions and follows the Create rule, so the returned
    // dictionary is owned by us.
    let Some(raw) = (unsafe { CFNetworkCopySystemProxySettings() }) else {
        return Err(DriverError::Os {
            operation: "system_proxy",
            message: "CFNetwork returned no proxy settings".into(),
        });
    };
    // SAFETY: `raw` is a +1 reference (Create rule).
    let settings: CFRetained<CFDictionary> = unsafe { CFRetained::from_raw(raw) };
    // SAFETY: the proxy dictionary maps CFString keys to CF values.
    let settings: &CFDictionary<CFString, CFType> = unsafe { settings.cast_unchecked() };
    parse(|key| {
        let value = settings.get(&CFString::from_str(key))?;
        if let Some(n) = value.downcast_ref::<CFNumber>() {
            n.as_i64().map(Value::Number)
        } else {
            value
                .downcast_ref::<CFString>()
                .map(|s| Value::Text(s.to_string()))
        }
    })
}

/// Reads the `HTTPS*` and `HTTP*` entries: a proxy counts when its `…Enable` is non-zero and it
/// has a non-empty host and a valid port. Automatic configuration (`ProxyAutoConfigEnable`,
/// `ProxyAutoDiscoveryEnable`) with no manual proxy is an error: the proxy exists but is not read.
fn parse(get: impl Fn(&str) -> Option<Value>) -> Result<SystemProxy> {
    let enabled = |key: &str| matches!(get(key), Some(Value::Number(n)) if n != 0);
    let server = |scheme: &str| {
        let number = |key: &str| match get(&format!("{scheme}{key}")) {
            Some(Value::Number(n)) => Some(n),
            _ => None,
        };
        if !enabled(&format!("{scheme}Enable")) {
            return None;
        }
        let Some(Value::Text(host)) = get(&format!("{scheme}Proxy")) else {
            return None;
        };
        let host = host.trim();
        let port = u16::try_from(number("Port")?).ok().filter(|&p| p != 0)?;
        (!host.is_empty()).then(|| ProxyServer {
            host: host.to_string(),
            port,
        })
    };
    let proxy = SystemProxy {
        https: server("HTTPS"),
        http: server("HTTP"),
    };
    let automatic = enabled("ProxyAutoConfigEnable") || enabled("ProxyAutoDiscoveryEnable");
    if proxy == SystemProxy::default() && automatic {
        return Err(DriverError::Os {
            operation: "system_proxy",
            message: "the system proxy is set by auto-configuration (PAC), which is not \
                      followed; set a manual HTTPS proxy"
                .into(),
        });
    }
    Ok(proxy)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn parse_map(pairs: &[(&str, Value)]) -> SystemProxy {
        let map: HashMap<String, Value> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        parse(|key| map.get(key).cloned()).expect("parse")
    }

    fn server(host: &str, port: u16) -> Option<ProxyServer> {
        Some(ProxyServer {
            host: host.into(),
            port,
        })
    }

    #[test]
    fn reads_enabled_https_and_http() {
        let proxy = parse_map(&[
            ("HTTPSEnable", Value::Number(1)),
            ("HTTPSProxy", Value::Text("127.0.0.1".into())),
            ("HTTPSPort", Value::Number(7897)),
            ("HTTPEnable", Value::Number(1)),
            ("HTTPProxy", Value::Text("proxy.local".into())),
            ("HTTPPort", Value::Number(8080)),
        ]);
        assert_eq!(proxy.https, server("127.0.0.1", 7897));
        assert_eq!(proxy.http, server("proxy.local", 8080));
    }

    #[test]
    fn disabled_proxy_is_none_even_with_host() {
        let proxy = parse_map(&[
            ("HTTPSEnable", Value::Number(0)),
            ("HTTPSProxy", Value::Text("127.0.0.1".into())),
            ("HTTPSPort", Value::Number(7897)),
        ]);
        assert_eq!(proxy, SystemProxy::default());
    }

    #[test]
    fn empty_dictionary_is_no_proxy() {
        assert_eq!(parse_map(&[]), SystemProxy::default());
    }

    #[test]
    fn rejects_missing_host_and_bad_ports() {
        let enabled = |host: &str, port: i64| {
            parse_map(&[
                ("HTTPSEnable", Value::Number(1)),
                ("HTTPSProxy", Value::Text(host.into())),
                ("HTTPSPort", Value::Number(port)),
            ])
            .https
        };
        assert_eq!(enabled("  ", 7897), None);
        assert_eq!(enabled("h", 0), None);
        assert_eq!(enabled("h", 70_000), None);
        assert_eq!(enabled(" h ", 1), server("h", 1));
    }

    #[test]
    fn auto_config_without_manual_proxy_is_an_error() {
        let map = |pairs: Vec<(&str, Value)>| -> HashMap<String, Value> {
            pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
        };
        for key in ["ProxyAutoConfigEnable", "ProxyAutoDiscoveryEnable"] {
            let only_auto = map(vec![(key, Value::Number(1))]);
            assert!(parse(|k| only_auto.get(k).cloned()).is_err(), "{key}");
        }
        // A manual proxy beside PAC is still used.
        let both = map(vec![
            ("ProxyAutoConfigEnable", Value::Number(1)),
            ("HTTPSEnable", Value::Number(1)),
            ("HTTPSProxy", Value::Text("h".into())),
            ("HTTPSPort", Value::Number(1)),
        ]);
        assert_eq!(
            parse(|k| both.get(k).cloned()).unwrap().https,
            server("h", 1)
        );
    }

    #[test]
    fn reads_the_live_settings() {
        // Whatever this Mac has; only checks the call and the cast succeed. A PAC-only Mac
        // reports that as an error, which is fine here.
        match system_proxy() {
            Ok(_) => {}
            Err(DriverError::Os { message, .. }) => assert!(message.contains("PAC"), "{message}"),
            Err(e) => panic!("{e}"),
        }
    }
}
