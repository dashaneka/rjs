use std::sync::{Arc, RwLock};
use std::time::Duration;

use reqwest::Url;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, HeaderMap, HeaderValue};

use crate::Result;

pub(crate) const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

/// HTTP client shared by extractors and the downloader, so cookies a site sets
/// while looking up a video are sent again when downloading it.
#[derive(Clone)]
pub struct Client {
    pub(crate) http: reqwest::Client,
    /// Same as `http` but never says which site it's connecting to; see [`hidden_name`].
    hidden: reqwest::Client,
    jar: Arc<Jar>,
    youtube_visitor: Arc<RwLock<Option<String>>>,
}

/// HTTP configuration shared by extractors and downloads.
#[derive(Clone)]
pub struct ClientBuilder {
    connect_timeout: Duration,
    read_timeout: Duration,
    user_agent: String,
    proxy: Option<String>,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(30),
            user_agent: BROWSER_UA.into(),
            proxy: None,
        }
    }
}

impl ClientBuilder {
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }
    /// Explicit proxy for both extraction and downloads; ordinary environment proxies remain the default.
    pub fn proxy(mut self, url: impl Into<String>) -> Self {
        self.proxy = Some(url.into());
        self
    }
    pub fn build(self) -> Result<Client> {
        Client::configured(self)
    }
}

pub(crate) struct Page {
    /// Final URL after redirects.
    pub url: Url,
    pub html: String,
}

impl Client {
    pub fn new() -> Result<Self> {
        Self::builder().build()
    }

    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    fn configured(settings: ClientBuilder) -> Result<Self> {
        // Fails only when a provider is already installed, which is just as good.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let jar = Arc::new(Jar::default());
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

        let proxy = settings
            .proxy
            .as_deref()
            .map(reqwest::Proxy::all)
            .transpose()?;
        let builder = || {
            let mut builder = reqwest::Client::builder()
                .user_agent(&settings.user_agent)
                .default_headers(headers.clone())
                .cookie_provider(jar.clone())
                .connect_timeout(settings.connect_timeout)
                .read_timeout(settings.read_timeout)
                .tcp_nodelay(true)
                .pool_max_idle_per_host(32)
                .pool_idle_timeout(Duration::from_secs(90));
            // Loopback fixtures must not depend on a runner's proxy environment.
            // Explicit proxies configured below still work in proxy-specific tests.
            #[cfg(test)]
            {
                builder = builder.no_proxy();
            }
            if let Some(proxy) = &proxy {
                builder = builder.proxy(proxy.clone());
            }
            builder
        };
        let http = builder().build()?;
        let hidden = builder()
            .tls_backend_preconfigured(hidden_name::tls_config()?)
            .build()?;
        Ok(Self {
            http,
            hidden,
            jar,
            youtube_visitor: Arc::new(RwLock::new(None)),
        })
    }

    /// The client to reach `url` with: sites that networks block by name get one
    /// that doesn't send it.
    pub(crate) fn http_for(&self, url: &str) -> &reqwest::Client {
        let host = Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned));
        match host {
            Some(host) if hidden_name::wanted(&host) => &self.hidden,
            _ => &self.http,
        }
    }

    /// Loads a web page the way a browser navigating to it would.
    pub(crate) async fn page(&self, url: &str) -> Result<Page> {
        for attempt in 0..3 {
            let result = async {
                let response = self
                    .http_for(url)
                    .get(url)
                    .header(
                        ACCEPT,
                        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    )
                    .header("Sec-Fetch-Dest", "document")
                    .header("Sec-Fetch-Mode", "navigate")
                    .header("Sec-Fetch-Site", "none")
                    .header("Upgrade-Insecure-Requests", "1")
                    .send()
                    .await?;
                // Retry transient server errors, not login/check pages or permanent failures.
                if response.status().is_server_error() {
                    response.error_for_status_ref()?;
                }
                Ok(Page {
                    url: response.url().clone(),
                    html: response.text().await?,
                })
            }
            .await;
            let result = result.map_err(crate::Error::Network);
            if let Err(error) = &result
                && attempt < 2
                && error.is_retryable()
            {
                tokio::time::sleep(Duration::from_millis(200 * (1 << attempt))).await;
                continue;
            }
            return result;
        }
        unreachable!("bounded retry loop always returns")
    }

    /// Sends these cookies (e.g. a logged-in session) with every matching request.
    /// Returns how many were added; cookies for other sites are ignored.
    pub fn add_cookies(&self, cookies: &[crate::Cookie]) -> usize {
        let mut added = 0;
        for c in cookies
            .iter()
            .filter(|c| crate::cookies::for_supported_site(&c.domain))
        {
            let host = c.domain.trim_start_matches('.');
            if c.name.is_empty()
                || c.name.contains([';', '=', '\r', '\n'])
                || c.value.contains([';', '\r', '\n'])
            {
                continue;
            }
            let path = if c.path.starts_with('/') && !c.path.contains([';', '\r', '\n']) {
                c.path.as_str()
            } else {
                "/"
            };
            let Ok(url) = Url::parse(&format!("https://{host}{path}")) else {
                continue;
            };
            let mut header = format!("{}={}; Path={path}", c.name, c.value);
            if c.include_subdomains {
                header += &format!("; Domain={host}");
            }
            if c.secure {
                header += "; Secure";
            }
            self.jar.add_cookie_str(&header, &url);
            added += 1;
        }
        added
    }

    /// Stores a cookie as if `url` had sent it in a `Set-Cookie` header.
    pub(crate) fn set_cookie(&self, set_cookie: &str, url: &Url) {
        self.jar.add_cookie_str(set_cookie, url);
    }

    pub(crate) fn cookie(&self, url: &Url, name: &str) -> Option<String> {
        let header = self.jar.cookies(url)?;
        header
            .to_str()
            .ok()?
            .split("; ")
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
            .map(str::to_owned)
    }

    pub(crate) fn youtube_visitor(&self) -> Option<String> {
        self.youtube_visitor
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub(crate) fn set_youtube_visitor(&self, visitor: String) {
        if let Ok(mut guard) = self.youtube_visitor.write() {
            *guard = Some(visitor);
        }
    }
}

/// Some networks block sites by reading the name a client sends in plain text
/// at the start of a TLS connection. Leaving it out gets through, and the server
/// then shows its operator's default certificate instead of the site's.
mod hidden_name {
    use std::sync::Arc;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};
    use sha2::{Digest, Sha256};

    /// Sites (and their video servers) that get through only without a name.
    const HOSTS: &[&str] = &[
        "xvideos.com",
        "xvideos2.com",
        "xvideos.es",
        "xvideos-cdn.com",
        "xnxx.com",
        "xnxx2.com",
        "xnxx3.com",
        "xnxx-cdn.com",
    ];

    /// Default certificates those servers are trusted to show instead.
    const OPERATOR_NAMES: &[&str] = &["www.cdn77.com"];

    /// SHA-256 of the site's own default certificate (`fallback.wgcz.net`, valid
    /// until 2036), which is self-signed and so can only be trusted by pinning.
    const PINNED: &str = "2fdbe574b58920d423681deecbb69e988c23aa6308f23904f34bfcd8037232a2";

    pub(super) fn wanted(host: &str) -> bool {
        HOSTS
            .iter()
            .any(|d| host == *d || host.strip_suffix(d).is_some_and(|s| s.ends_with('.')))
    }

    pub(super) fn tls_config() -> crate::Result<rustls::ClientConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = rustls_platform_verifier::Verifier::new(provider.clone())?;
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(OperatorNames(verifier)))
            .with_no_client_auth();
        config.enable_sni = false;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }

    fn is_pinned(cert: &CertificateDer<'_>) -> bool {
        let digest = Sha256::digest(cert.as_ref());
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            == PINNED
    }

    /// Checks certificates as usual, but also accepts the pinned one or one made
    /// out to a known operator.
    #[derive(Debug)]
    struct OperatorNames(rustls_platform_verifier::Verifier);

    impl ServerCertVerifier for OperatorNames {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            intermediates: &[CertificateDer<'_>],
            server_name: &ServerName<'_>,
            ocsp_response: &[u8],
            now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            let verify = |name: &ServerName<'_>| {
                self.0
                    .verify_server_cert(end_entity, intermediates, name, ocsp_response, now)
            };
            match verify(server_name) {
                Err(Error::InvalidCertificate(_)) if is_pinned(end_entity) => {
                    Ok(ServerCertVerified::assertion())
                }
                Err(Error::InvalidCertificate(
                    CertificateError::NotValidForName
                    | CertificateError::NotValidForNameContext { .. },
                )) => OPERATOR_NAMES
                    .iter()
                    .filter_map(|n| ServerName::try_from(*n).ok())
                    .find_map(|n| verify(&n).ok())
                    .ok_or(Error::InvalidCertificate(CertificateError::NotValidForName)),
                result => result,
            }
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.0.verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_verify_schemes()
        }
    }

    #[test]
    fn hides_only_listed_sites() {
        assert!(wanted("www.xvideos.com"));
        assert!(wanted("mp4-cdn77.xvideos-cdn.com"));
        assert!(wanted("xnxx.com"));
        assert!(!wanted("notxnxx.com"));
        assert!(!wanted("www.pornhub.com"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cookie;

    #[tokio::test]
    async fn configured_page_retries_transient_server_error_and_sends_user_agent() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/page", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for status in ["503 Service Unavailable", "200 OK"] {
                let mut socket = crate::test_http::accept(&listener).unwrap();
                let request = crate::test_http::request(&mut socket).unwrap();
                assert!(
                    String::from_utf8(request)
                        .unwrap()
                        .to_ascii_lowercase()
                        .contains("user-agent: rjs-test/1.0")
                );
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                )
                .unwrap();
            }
        });
        let client = Client::builder()
            .user_agent("rjs-test/1.0")
            .connect_timeout(Duration::from_secs(1))
            .read_timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        assert_eq!(client.page(&url).await.unwrap().html, "ok");
        server.join().unwrap();
    }

    fn cookie(domain: &str, name: &str) -> Cookie {
        Cookie {
            domain: domain.into(),
            include_subdomains: domain.starts_with('.'),
            path: "/".into(),
            secure: true,
            name: name.into(),
            value: "v".into(),
        }
    }

    #[test]
    fn added_cookies_reach_matching_sites_only() {
        let client = Client::new().unwrap();
        let added = client.add_cookies(&[
            cookie(".instagram.com", "sessionid"),
            cookie("www.tiktok.com", "tt"),
            cookie(".example.com", "other"),
            Cookie {
                value: "a; Domain=evil.com".into(),
                ..cookie(".instagram.com", "bad")
            },
        ]);
        assert_eq!(added, 2);

        let url = |s| Url::parse(s).unwrap();
        assert!(
            client
                .cookie(&url("https://i.instagram.com/api/"), "sessionid")
                .is_some()
        );
        assert!(
            client
                .cookie(&url("https://www.tiktok.com/@a"), "tt")
                .is_some()
        );
        assert!(client.cookie(&url("https://m.tiktok.com/"), "tt").is_none());
    }
}
