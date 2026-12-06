//! How servers' certificates are checked.
//!
//! On desktops the system checks them (its own list of trusted
//! authorities). On Android that needs a Java helper and a setup call this
//! kind of app (no Java code) doesn't have, and without them the first
//! secure connection panicked: signing in hung forever. So on Android the
//! certificates are checked in the app, against Mozilla's list of trusted
//! authorities (the one Firefox uses), which is built in, plus the ones
//! the phone's user added themself (the app reads those from Android at
//! start: see [`add_roots`]).

/// Authorities the user added to the phone themself (DER), trusted too.
#[cfg(target_os = "android")]
static EXTRA: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());

/// Trusts these authorities as well (the ones added to the phone by its
/// user), for connections made from now on.
#[cfg(target_os = "android")]
pub fn add_roots(der: Vec<Vec<u8>>) {
    EXTRA.lock().unwrap().extend(der);
}

/// Mozilla's trusted authorities and the user's own, for
/// [`matrix_sdk::ClientBuilder::add_root_certificates`].
#[cfg(target_os = "android")]
pub fn roots() -> Vec<reqwest::Certificate> {
    let mut out: Vec<reqwest::Certificate> = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().filter_map(|c| reqwest::Certificate::from_der(c.as_ref()).ok()).collect();
    out.extend(EXTRA.lock().unwrap().iter().filter_map(|c| reqwest::Certificate::from_der(c).ok()));
    out
}

/// Starts an HTTP client that checks certificates the way that works here.
/// Every client the app makes itself starts from this.
/// Redirects are followed (at most 5) but never from https to plain http,
/// where what's sent next could be read and changed on the way; clients that
/// check each redirect themselves set their own policy.
pub fn http_builder() -> reqwest::ClientBuilder {
    let b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::custom(|attempt| {
        let downgrade = attempt.previous().last().is_some_and(|p| p.scheme() == "https") && attempt.url().scheme() != "https";
        if downgrade {
            attempt.error("refused a redirect from https to plain http")
        } else if attempt.previous().len() > 5 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    }));
    #[cfg(target_os = "android")]
    let b = b.tls_certs_only(roots());
    b
}

#[cfg(test)]
mod tests {
    /// The post-quantum hybrid is offered first, for every connection.
    #[test]
    fn post_quantum_key_exchange_comes_first() {
        let groups = rustls::crypto::aws_lc_rs::default_provider().kx_groups;
        assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }

    /// Against a real server that has it (needs the network): the hybrid
    /// is what's agreed.
    #[test]
    #[ignore]
    fn a_real_server_agrees_on_it() {
        use std::io::{Read, Write};
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
        let config = std::sync::Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
        let mut conn = rustls::ClientConnection::new(config, "cloudflare.com".try_into().unwrap()).unwrap();
        let mut sock = std::net::TcpStream::connect("cloudflare.com:443").unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut sock);
        tls.write_all(b"HEAD / HTTP/1.1\r\nHost: cloudflare.com\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = Vec::new();
        let _ = tls.read_to_end(&mut out);
        let group = conn.negotiated_key_exchange_group().unwrap().name();
        eprintln!("agreed: {group:?}");
        assert_eq!(group, rustls::NamedGroup::X25519MLKEM768);
    }
}
