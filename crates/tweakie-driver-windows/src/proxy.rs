//! The system HTTP(S) proxy: the manual proxy of the user's Internet Options (Settings → Network
//! → Proxy), read with `WinHttpGetIEProxyConfigForCurrentUser`. A proxy auto-config (PAC) script
//! or auto-detect would need a per-URL lookup and is not followed: when one is on and no manual
//! proxy is set, [`system_proxy`] reports an error rather than an empty proxy, so the caller can
//! tell a PAC-managed machine from one with no proxy instead of connecting directly.

use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WinHttpGetIEProxyConfigForCurrentUser,
};
use windows::core::PWSTR;

use tweakie_driver::{DriverError, ProxyServer, Result, SystemProxy};

pub(crate) fn system_proxy() -> Result<SystemProxy> {
    let mut config = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    // SAFETY: `config` is a valid out pointer; on success its strings are ours to free.
    unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut config) }.map_err(|e| DriverError::Os {
        operation: "system_proxy",
        message: e.message(),
    })?;
    // Read the flags before the strings are freed; they live in the struct, not the strings.
    let auto_detect = config.fAutoDetect.as_bool();
    let auto_config = !config.lpszAutoConfigUrl.is_null();
    // SAFETY: each string is null or a NUL-terminated wide string WinHTTP allocated.
    let proxy = unsafe {
        let proxy = take(config.lpszProxy);
        let _ = take(config.lpszProxyBypass);
        let _ = take(config.lpszAutoConfigUrl);
        proxy
    };
    from_config(proxy, auto_detect, auto_config)
}

/// What a WinHTTP answer means once its strings are read: a manual list is parsed; auto-detect or
/// a PAC script with no manual proxy is an error, not an empty proxy.
fn from_config(proxy: Option<String>, auto_detect: bool, auto_config: bool) -> Result<SystemProxy> {
    match proxy {
        Some(list) => Ok(parse(&list)),
        None if auto_detect || auto_config => Err(DriverError::Os {
            operation: "system_proxy",
            message: "the proxy is set by a PAC script or auto-detect, which Tweakie does not \
                      follow"
                .into(),
        }),
        None => Ok(SystemProxy::default()),
    }
}

/// Reads and frees one string WinHTTP allocated with `GlobalAlloc`.
///
/// # Safety
/// `s` is null or a NUL-terminated wide string from `GlobalAlloc` that nothing else frees.
unsafe fn take(s: PWSTR) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a NUL-terminated wide string.
    let text = unsafe { s.to_string() }.ok();
    // SAFETY: allocated by WinHTTP with GlobalAlloc; freed exactly once here.
    let _ = unsafe { GlobalFree(Some(HGLOBAL(s.0.cast()))) };
    text
}

/// Parses a WinINet proxy list: entries separated by `;` or whitespace, each `host:port` (every
/// protocol) or `scheme=host:port` (one protocol), the address optionally prefixed `http://` or
/// `https://` in any case. A per-scheme entry wins over a shared one; a missing port is 80.
fn parse(list: &str) -> SystemProxy {
    let (mut shared, mut https, mut http) = (None, None, None);
    for entry in list
        .split([';', ' ', '\t', '\r', '\n'])
        .filter(|e| !e.is_empty())
    {
        let (scheme, address) = match entry.split_once('=') {
            Some((scheme, address)) => (Some(scheme.trim().to_ascii_lowercase()), address),
            None => (None, entry),
        };
        let Some(server) = server(address) else {
            continue;
        };
        match scheme.as_deref() {
            None => shared = shared.or(Some(server)),
            Some("https") => https = https.or(Some(server)),
            Some("http") => http = http.or(Some(server)),
            Some(_) => {} // socks, ftp: not an HTTP proxy
        }
    }
    SystemProxy {
        https: https.or_else(|| shared.clone()),
        http: http.or(shared),
    }
}

fn server(address: &str) -> Option<ProxyServer> {
    let address = address.trim();
    let address = strip_scheme(address).trim_end_matches('/');
    let (host, port) = match address.rsplit_once(':') {
        // Not the colon inside a bare IPv6 address.
        Some((host, port)) if !port.contains(']') && !host.ends_with(':') => {
            (host, port.parse::<u16>().ok().filter(|&p| p != 0)?)
        }
        _ => (address, 80),
    };
    (!host.is_empty()).then(|| ProxyServer {
        host: host.to_string(),
        port,
    })
}

/// Drops an `http://` or `https://` prefix in any case; anything else is returned unchanged.
fn strip_scheme(address: &str) -> &str {
    ["http://", "https://"]
        .into_iter()
        .find_map(|scheme| {
            address
                .get(..scheme.len())
                .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
                .map(|_| &address[scheme.len()..])
        })
        .unwrap_or(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(host: &str, port: u16) -> Option<ProxyServer> {
        Some(ProxyServer {
            host: host.into(),
            port,
        })
    }

    #[test]
    fn one_address_serves_both() {
        let proxy = parse("127.0.0.1:7897");
        assert_eq!(proxy.https, at("127.0.0.1", 7897));
        assert_eq!(proxy.http, at("127.0.0.1", 7897));
    }

    #[test]
    fn per_scheme_entries() {
        let proxy = parse("http=web:8080;https=secure:8443;socks=s:1080");
        assert_eq!(proxy.https, at("secure", 8443));
        assert_eq!(proxy.http, at("web", 8080));
    }

    #[test]
    fn per_scheme_wins_over_shared() {
        let proxy = parse("shared:1 https=http://secure:2/");
        assert_eq!(proxy.https, at("secure", 2));
        assert_eq!(proxy.http, at("shared", 1));
    }

    #[test]
    fn scheme_prefix_in_any_case() {
        assert_eq!(parse("https=HTTP://secure:2").https, at("secure", 2));
        assert_eq!(parse("http=HTTPS://web:1").http, at("web", 1));
        assert_eq!(parse("HTTPS://shared:3").http, at("shared", 3));
        assert_eq!(parse("https=HtTpS://s:4/").https, at("s", 4));
    }

    #[test]
    fn auto_config_without_manual_proxy_is_an_error() {
        assert!(from_config(None, true, false).is_err());
        assert!(from_config(None, false, true).is_err());
        assert_eq!(from_config(None, false, false), Ok(SystemProxy::default()));
        // A manual proxy is used even when auto-detect is also on.
        let proxy = from_config(Some("127.0.0.1:7890".into()), true, true).unwrap();
        assert_eq!(proxy.https, at("127.0.0.1", 7890));
    }

    #[test]
    fn default_port_and_bad_entries() {
        assert_eq!(parse("proxy").http, at("proxy", 80));
        assert_eq!(parse("[::1]:3128").https, at("[::1]", 3128));
        assert_eq!(parse("h:0;h:x;=;"), SystemProxy::default());
        assert_eq!(parse(""), SystemProxy::default());
    }
}
