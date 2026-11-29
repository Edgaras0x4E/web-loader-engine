use crate::error::Result;
use crate::services::security::{IpNetwork, SecurityService};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use url::{Position, Url};

const MAX_HEAD_BYTES: usize = 64 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type Remote = Box<dyn Stream>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyKind {
    Http,
    Https,
    Socks5,
    Socks4,
    Socks4a,
}

/// The proxy of the operator, from `HTTPS_PROXY` or `HTTP_PROXY`, and the hosts
/// of `NO_PROXY` that do not use it.
pub struct Upstream {
    kind: ProxyKind,
    host: String,
    port: u16,
    credentials: Option<(String, String)>,
    no_proxy: Vec<String>,
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let value = u32::from(chunk[0]) << 16 | u32::from(second) << 8 | u32::from(third);
        output.push(ALPHABET[(value >> 18) as usize & 63] as char);
        output.push(ALPHABET[(value >> 12) as usize & 63] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[(value >> 6) as usize & 63] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[value as usize & 63] as char
        } else {
            '='
        });
    }
    output
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                output.push(byte);
                index += 3;
            }
            (byte, _) => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

impl Upstream {
    /// Returns `None` for a proxy scheme that the engine proxy cannot use.
    pub fn parse(proxy_url: &str, no_proxy: &str) -> Option<Self> {
        let url = Url::parse(proxy_url).ok()?;
        let (kind, default_port) = match url.scheme() {
            "http" => (ProxyKind::Http, 80),
            "https" => (ProxyKind::Https, 443),
            "socks5" | "socks5h" | "socks" => (ProxyKind::Socks5, 1080),
            "socks4" => (ProxyKind::Socks4, 1080),
            "socks4a" => (ProxyKind::Socks4a, 1080),
            _ => return None,
        };
        let host = url
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();

        let user = percent_decode(url.username());
        let password = percent_decode(url.password().unwrap_or(""));
        let credentials = (!user.is_empty()).then_some((user, password));

        Some(Self {
            kind,
            host,
            port: url.port().unwrap_or(default_port),
            credentials,
            no_proxy: no_proxy
                .split(',')
                .map(|entry| entry.trim().to_lowercase())
                .filter(|entry| !entry.is_empty())
                .collect(),
        })
    }

    fn bypasses(&self, host: &str, port: u16) -> bool {
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_lowercase();
        let ip = host.parse::<IpAddr>().ok();

        self.no_proxy.iter().any(|entry| {
            // `host:port` and `[address]:port`. An IPv6 address without brackets has no port.
            let (entry, entry_port) = match entry.rsplit_once(':') {
                Some((left, right))
                    if !right.is_empty()
                        && right.bytes().all(|byte| byte.is_ascii_digit())
                        && (!left.contains(':') || left.ends_with(']')) =>
                {
                    (left, right.parse::<u16>().ok())
                }
                _ => (entry.as_str(), None),
            };
            if entry_port.is_some_and(|entry_port| entry_port != port) {
                return false;
            }
            let entry = entry.trim_start_matches('[').trim_end_matches(']');

            if entry == "*" {
                return true;
            }
            if entry == "<local>" {
                return ip.is_none() && !host.contains('.');
            }
            if let (Some(ip), Some(network)) = (ip, IpNetwork::parse(entry)) {
                return network.contains(ip);
            }
            match entry.strip_prefix("*.").or_else(|| entry.strip_prefix('.')) {
                Some(suffix) => host.ends_with(&format!(".{}", suffix)),
                None => host == entry,
            }
        })
    }

    fn authorization(&self) -> Option<String> {
        let (user, password) = self.credentials.as_ref()?;
        Some(format!(
            "Basic {}",
            base64(format!("{}:{}", user, password).as_bytes())
        ))
    }

    /// An HTTP proxy resolves the host name itself. A SOCKS proxy gets the checked address.
    pub fn resolves_names(&self) -> bool {
        matches!(self.kind, ProxyKind::Http | ProxyKind::Https)
    }

    /// Asks an HTTP operator proxy for a loopback address. A proxy that denies
    /// private addresses answers 403. Returns `None` when there is no answer.
    pub async fn denies_private_addresses(&self) -> Option<bool> {
        let mut remote = connect_http_proxy(self).await?;

        let mut request = String::from(
            "GET http://127.0.0.1/ HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Connection: close\r\nConnection: close\r\n",
        );
        if let Some(authorization) = self.authorization() {
            request.push_str(&format!("Proxy-Authorization: {}\r\n", authorization));
        }
        request.push_str("\r\n");
        remote.write_all(request.as_bytes()).await.ok()?;

        let mut status = [0u8; 12];
        tokio::time::timeout(CONNECT_TIMEOUT, remote.read_exact(&mut status))
            .await
            .ok()?
            .ok()?;
        Some(&status[9..12] == b"403")
    }
}

/// A forward proxy on loopback for Chromium. Every connection of the browser
/// goes through it: tabs, popups, workers and WebSockets. It resolves the host,
/// applies the address rules and connects to the checked address, so a second
/// DNS answer cannot change the destination. With an operator proxy it sends the
/// checked request to that proxy, which then makes the connection.
pub struct EgressProxy {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl EgressProxy {
    pub async fn start(security: Arc<SecurityService>, upstream: Option<Upstream>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let upstream = upstream.map(Arc::new);

        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((client, _)) => {
                        let security = security.clone();
                        let upstream = upstream.clone();
                        tokio::spawn(async move {
                            if let Err(e) = serve(client, &security, upstream.as_deref()).await {
                                debug!("Egress connection closed: {}", e);
                            }
                        });
                    }
                    Err(e) => {
                        warn!("Egress proxy failed to accept a connection: {}", e);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });

        Ok(Self { addr, task })
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ProxyRequest {
    host: String,
    port: u16,
    /// The request for the origin server. `None` for CONNECT.
    forward: Option<Vec<u8>>,
    /// The request for the operator proxy, without the empty line at its end.
    for_proxy: Vec<u8>,
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|start| start + 4)
}

async fn read_head(client: &mut TcpStream) -> std::io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    loop {
        if let Some(end) = find_head_end(&buffer) {
            let rest = buffer.split_off(end);
            return Ok(Some((buffer, rest)));
        }
        if buffer.len() > MAX_HEAD_BYTES {
            return Ok(None);
        }

        let read = client.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn parse_head(head: &[u8]) -> Option<ProxyRequest> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?;
    let target = request_line.next()?;
    let version = request_line.next()?;

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = target.rsplit_once(':')?;
        return Some(ProxyRequest {
            host: host.to_string(),
            port: port.parse().ok()?,
            forward: None,
            for_proxy: head[..head.len() - 2].to_vec(),
        });
    }

    let url = Url::parse(target).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?.to_string();
    let port = url.port_or_known_default()?;

    let mut headers = String::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "proxy-connection" | "proxy-authorization" | "connection" | "keep-alive"
        ) {
            continue;
        }
        headers.push_str(line);
        headers.push_str("\r\n");
    }

    // One request for each connection: the next request can be for a different host.
    let forward = format!(
        "{} {} {}\r\n{}Connection: close\r\n\r\n",
        method,
        &url[Position::BeforePath..],
        version,
        headers
    );
    let for_proxy = format!(
        "{} {} {}\r\n{}Proxy-Connection: close\r\nConnection: close\r\n",
        method, target, version, headers
    );

    Some(ProxyRequest {
        host,
        port,
        forward: Some(forward.into_bytes()),
        for_proxy: for_proxy.into_bytes(),
    })
}

// A host can have an address that the network cannot reach, such as IPv6 without
// a route. All addresses are tried at the same time and the first connection wins.
async fn connect_any(addrs: &[SocketAddr]) -> Option<TcpStream> {
    if addrs.is_empty() {
        return None;
    }

    let attempts = addrs.iter().map(|addr| {
        Box::pin(async move {
            match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => Ok(stream),
                _ => Err(()),
            }
        })
    });

    futures::future::select_ok(attempts)
        .await
        .ok()
        .map(|(stream, _)| stream)
}

async fn respond(client: &mut TcpStream, status: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        status
    );
    client.write_all(response.as_bytes()).await?;
    client.shutdown().await
}

async fn connect_operator_proxy(upstream: &Upstream) -> Option<TcpStream> {
    let address = (upstream.host.as_str(), upstream.port);
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .ok()?
        .ok()
}

async fn connect_http_proxy(upstream: &Upstream) -> Option<Remote> {
    let stream = connect_operator_proxy(upstream).await?;
    if upstream.kind != ProxyKind::Https {
        return Some(Box::new(stream));
    }

    let connector = tokio_native_tls::native_tls::TlsConnector::new().ok()?;
    let connector = tokio_native_tls::TlsConnector::from(connector);
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(&upstream.host, stream))
        .await
        .ok()?
        .ok()?;
    Some(Box::new(stream))
}

fn socks_refused() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        "the SOCKS proxy refused the connection",
    )
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    target: SocketAddr,
    credentials: Option<&(String, String)>,
) -> std::io::Result<()> {
    let methods: &[u8] = if credentials.is_some() {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(methods).await?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await?;

    match (method, credentials) {
        ([0x05, 0x00], _) => {}
        ([0x05, 0x02], Some((user, password))) => {
            let user_length = u8::try_from(user.len()).map_err(|_| socks_refused())?;
            let password_length = u8::try_from(password.len()).map_err(|_| socks_refused())?;
            let mut login = vec![0x01, user_length];
            login.extend_from_slice(user.as_bytes());
            login.push(password_length);
            login.extend_from_slice(password.as_bytes());
            stream.write_all(&login).await?;

            let mut status = [0u8; 2];
            stream.read_exact(&mut status).await?;
            if status[1] != 0x00 {
                return Err(socks_refused());
            }
        }
        _ => return Err(socks_refused()),
    }

    let mut request = vec![0x05, 0x01, 0x00];
    match target.ip() {
        IpAddr::V4(ip) => {
            request.push(0x01);
            request.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            request.push(0x04);
            request.extend_from_slice(&ip.octets());
        }
    }
    request.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&request).await?;

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await?;
    if reply[0] != 0x05 || reply[1] != 0x00 {
        return Err(socks_refused());
    }
    let address_length = match reply[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length).await?;
            usize::from(length[0])
        }
        _ => return Err(socks_refused()),
    };
    let mut bound = vec![0u8; address_length + 2];
    stream.read_exact(&mut bound).await?;
    Ok(())
}

async fn socks4_handshake(
    stream: &mut TcpStream,
    ip: Ipv4Addr,
    port: u16,
    user: &str,
) -> std::io::Result<()> {
    let mut request = vec![0x04, 0x01];
    request.extend_from_slice(&port.to_be_bytes());
    request.extend_from_slice(&ip.octets());
    request.extend_from_slice(user.as_bytes());
    request.push(0x00);
    stream.write_all(&request).await?;

    let mut reply = [0u8; 8];
    stream.read_exact(&mut reply).await?;
    if reply[1] != 0x5a {
        return Err(socks_refused());
    }
    Ok(())
}

// The SOCKS proxy gets the checked address and not the host name, so it cannot
// resolve the name to a different address.
async fn connect_socks_proxy(upstream: &Upstream, addrs: &[SocketAddr]) -> Option<Remote> {
    let mut stream = connect_operator_proxy(upstream).await?;
    let ipv4 = addrs.iter().find(|addr| addr.is_ipv4()).copied();
    let target = ipv4.or_else(|| addrs.first().copied())?;
    let user = upstream
        .credentials
        .as_ref()
        .map(|(user, _)| user.as_str())
        .unwrap_or("");

    let handshake = async {
        match (upstream.kind, target) {
            (ProxyKind::Socks5, target) => {
                socks5_handshake(&mut stream, target, upstream.credentials.as_ref()).await
            }
            (_, SocketAddr::V4(target)) => {
                socks4_handshake(&mut stream, *target.ip(), target.port(), user).await
            }
            _ => Err(socks_refused()),
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, handshake)
        .await
        .ok()?
        .ok()?;
    Some(Box::new(stream))
}

async fn serve(
    mut client: TcpStream,
    security: &SecurityService,
    upstream: Option<&Upstream>,
) -> std::io::Result<()> {
    let head = tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut client)).await;
    let Ok(Ok(Some((head, rest)))) = head else {
        return Ok(());
    };

    let Some(request) = parse_head(&head) else {
        return respond(&mut client, "400 Bad Request").await;
    };

    let addrs = match security.resolve_allowed(&request.host, request.port).await {
        Ok(addrs) => addrs,
        Err(e) => {
            warn!(
                "Refused connection to {}:{}: {}",
                request.host, request.port, e
            );
            security.note_refusal(&request.host, e.into_reason());
            // No response: Chromium then reports a failed load, not a page.
            return client.shutdown().await;
        }
    };

    let operator_proxy =
        upstream.filter(|upstream| !upstream.bypasses(&request.host, request.port));
    // An HTTP proxy takes the proxy form of the request. A SOCKS proxy gives a
    // tunnel to the host, the same as a direct connection.
    let (remote, proxy_form) = match operator_proxy {
        None => (
            connect_any(&addrs)
                .await
                .map(|stream| Box::new(stream) as Remote),
            false,
        ),
        Some(upstream) if matches!(upstream.kind, ProxyKind::Http | ProxyKind::Https) => {
            (connect_http_proxy(upstream).await, true)
        }
        Some(upstream) => (connect_socks_proxy(upstream, &addrs).await, false),
    };
    let Some(mut remote) = remote else {
        return respond(&mut client, "502 Bad Gateway").await;
    };

    match (proxy_form, request.forward) {
        (true, _) => {
            remote.write_all(&request.for_proxy).await?;
            if let Some(authorization) = operator_proxy.and_then(Upstream::authorization) {
                let header = format!("Proxy-Authorization: {}\r\n", authorization);
                remote.write_all(header.as_bytes()).await?;
            }
            remote.write_all(b"\r\n").await?;
        }
        (false, Some(forward)) => remote.write_all(&forward).await?,
        (false, None) => {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?
        }
    }
    remote.write_all(&rest).await?;

    tokio::io::copy_bidirectional(&mut client, &mut remote).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::routing::get;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        proxy: EgressProxy,
        allowed: SocketAddr,
        private: SocketAddr,
        private_hits: Arc<AtomicUsize>,
    }

    async fn site(bind: &str, hits: Arc<AtomicUsize>) -> SocketAddr {
        let app = Router::new().route(
            "/hello",
            get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "hello from the site"
                }
            }),
        );
        let listener = TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    // 127.0.0.1 is on the allow list. 127.0.0.2 is not.
    async fn fixture() -> Fixture {
        let private_hits = Arc::new(AtomicUsize::new(0));
        let allowed = site("127.0.0.1:0", Arc::new(AtomicUsize::new(0))).await;
        let private = site("127.0.0.2:0", private_hits.clone()).await;

        let security = Arc::new(SecurityService::new(Config {
            allow_private_networks: vec!["127.0.0.1/32".to_string()],
            ..Config::default()
        }));
        let proxy = EgressProxy::start(security, None).await.unwrap();

        Fixture {
            proxy,
            allowed,
            private,
            private_hits,
        }
    }

    async fn exchange(stream: &mut TcpStream, request: &str) -> String {
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await;
        String::from_utf8_lossy(&response).to_string()
    }

    async fn through_proxy(fixture: &Fixture, request: &str) -> String {
        let mut stream = TcpStream::connect(fixture.proxy.addr).await.unwrap();
        exchange(&mut stream, request).await
    }

    #[tokio::test]
    async fn plain_request_to_an_allowed_address_is_forwarded() {
        let fixture = fixture().await;
        let request = format!(
            "GET http://{0}/hello?x=1 HTTP/1.1\r\nHost: {0}\r\nProxy-Connection: keep-alive\r\n\r\n",
            fixture.allowed
        );

        let response = through_proxy(&fixture, &request).await;

        assert!(response.starts_with("HTTP/1.1 200"), "{}", response);
        assert!(response.ends_with("hello from the site"), "{}", response);
    }

    #[tokio::test]
    async fn plain_request_to_a_private_address_gets_no_response() {
        let fixture = fixture().await;
        let request = format!(
            "GET http://{0}/hello HTTP/1.1\r\nHost: {0}\r\n\r\n",
            fixture.private
        );

        let response = through_proxy(&fixture, &request).await;

        assert_eq!(response, "");
        assert_eq!(fixture.private_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn connect_to_an_allowed_address_opens_a_tunnel() {
        let fixture = fixture().await;
        let mut stream = TcpStream::connect(fixture.proxy.addr).await.unwrap();

        stream
            .write_all(format!("CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n\r\n", fixture.allowed).as_bytes())
            .await
            .unwrap();
        let mut established = [0u8; 39];
        stream.read_exact(&mut established).await.unwrap();
        assert_eq!(&established[..], b"HTTP/1.1 200 Connection Established\r\n\r\n");

        let request = format!(
            "GET /hello HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            fixture.allowed
        );
        let response = exchange(&mut stream, &request).await;
        assert!(response.ends_with("hello from the site"), "{}", response);
    }

    #[tokio::test]
    async fn connect_to_a_private_address_gets_no_tunnel() {
        let fixture = fixture().await;
        let request = format!("CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n\r\n", fixture.private);

        let response = through_proxy(&fixture, &request).await;

        assert_eq!(response, "");
        assert_eq!(fixture.private_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn host_name_with_a_private_address_is_refused() {
        let hits = Arc::new(AtomicUsize::new(0));
        let loopback = site("127.0.0.1:0", hits.clone()).await;
        let security = Arc::new(SecurityService::new(Config {
            allow_private_networks: vec!["127.0.0.2/32".to_string()],
            ..Config::default()
        }));
        let proxy = EgressProxy::start(security, None).await.unwrap();
        let mut stream = TcpStream::connect(proxy.addr).await.unwrap();
        let request = format!(
            "GET http://localhost:{}/hello HTTP/1.1\r\nHost: localhost\r\n\r\n",
            loopback.port()
        );

        let response = exchange(&mut stream, &request).await;

        assert_eq!(response, "");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    fn allowing_loopback() -> Arc<SecurityService> {
        Arc::new(SecurityService::new(Config {
            allow_private_networks: vec!["127.0.0.1/32".to_string()],
            ..Config::default()
        }))
    }

    #[tokio::test]
    async fn request_goes_through_the_operator_proxy_after_the_check() {
        let fixture = fixture().await;
        let operator = Upstream::parse(&fixture.proxy.url(), "").unwrap();
        let front = EgressProxy::start(allowing_loopback(), Some(operator)).await.unwrap();

        let mut stream = TcpStream::connect(front.addr).await.unwrap();
        let request = format!(
            "GET http://{0}/hello HTTP/1.1\r\nHost: {0}\r\n\r\n",
            fixture.allowed
        );
        let response = exchange(&mut stream, &request).await;
        assert!(response.ends_with("hello from the site"), "{}", response);

        let mut stream = TcpStream::connect(front.addr).await.unwrap();
        let request = format!("CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n\r\n", fixture.allowed);
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut established = [0u8; 39];
        stream.read_exact(&mut established).await.unwrap();
        assert_eq!(&established[..], b"HTTP/1.1 200 Connection Established\r\n\r\n");

        let mut stream = TcpStream::connect(front.addr).await.unwrap();
        let request = format!(
            "GET http://{0}/hello HTTP/1.1\r\nHost: {0}\r\n\r\n",
            fixture.private
        );
        assert_eq!(exchange(&mut stream, &request).await, "");
        assert_eq!(fixture.private_hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn no_proxy_entries_select_the_hosts_that_do_not_use_the_operator_proxy() {
        let upstream = Upstream::parse(
            "http://proxy.example.com:3128",
            "example.org, *.internal.example.com, .corp.example.com, 10.0.0.0/8, 192.168.1.5, <local>, portal.example.com:8443, [fd00::5]:8080, fd00::7, fd12::/16",
        )
        .unwrap();

        for host in [
            "example.org",
            "EXAMPLE.ORG.",
            "a.internal.example.com",
            "x.y.corp.example.com",
            "10.1.2.3",
            "192.168.1.5",
            "wiki",
        ] {
            assert!(upstream.bypasses(host, 443), "{}", host);
        }
        for host in [
            "www.example.org",
            "internal.example.com",
            "corp.example.com",
            "11.0.0.1",
            "192.168.1.6",
            "example.com",
        ] {
            assert!(!upstream.bypasses(host, 443), "{}", host);
        }

        assert!(upstream.bypasses("portal.example.com", 8443));
        assert!(!upstream.bypasses("portal.example.com", 443));
        assert!(upstream.bypasses("[fd00::5]", 8080));
        assert!(!upstream.bypasses("fd00::5", 443));
        assert!(upstream.bypasses("fd00::7", 443));
        assert!(upstream.bypasses("fd12:3456::1", 80));
        assert!(!upstream.bypasses("fd13::1", 80));

        assert!(Upstream::parse("http://proxy.example.com:3128", "*").unwrap().bypasses("example.com", 80));
    }

    #[test]
    fn base64_matches_the_standard_test_vectors() {
        for (input, output) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), output);
        }
    }

    #[test]
    fn proxy_url_gives_the_credentials() {
        let with = |url: &str| Upstream::parse(url, "").unwrap().authorization();

        assert_eq!(
            with("http://Aladdin:open%20sesame@proxy.example.com:3128"),
            Some("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==".to_string())
        );
        assert_eq!(
            with("http://user%40corp:p%3Ass@proxy.example.com"),
            Some(format!("Basic {}", base64(b"user@corp:p:ss")))
        );
        assert_eq!(with("http://proxy.example.com:3128"), None);
    }

    async fn recording_proxy(status: &'static str) -> (SocketAddr, Arc<parking_lot::Mutex<Vec<String>>>) {
        let heads = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let recorded = heads.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    if let Ok(Some((head, _))) = read_head(&mut client).await {
                        recorded.lock().push(String::from_utf8_lossy(&head).to_string());
                        let response = format!(
                            "HTTP/1.1 {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            status
                        );
                        let _ = client.write_all(response.as_bytes()).await;
                    }
                });
            }
        });
        (addr, heads)
    }

    #[tokio::test]
    async fn request_to_the_operator_proxy_carries_the_credentials() {
        let fixture = fixture().await;
        let (operator, heads) = recording_proxy("200 OK").await;
        let upstream = Upstream::parse(&format!("http://alice:secret@{}", operator), "").unwrap();
        let front = EgressProxy::start(allowing_loopback(), Some(upstream)).await.unwrap();

        let mut stream = TcpStream::connect(front.addr).await.unwrap();
        let request = format!(
            "GET http://{0}/hello HTTP/1.1\r\nHost: {0}\r\nProxy-Connection: keep-alive\r\n\r\n",
            fixture.allowed
        );
        assert!(exchange(&mut stream, &request).await.ends_with("ok"));

        let mut stream = TcpStream::connect(front.addr).await.unwrap();
        let request = format!("CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n\r\n", fixture.allowed);
        assert!(exchange(&mut stream, &request).await.ends_with("ok"));

        let heads = heads.lock().clone();
        assert_eq!(heads.len(), 2);
        assert_eq!(
            heads[0],
            format!(
                "GET http://{0}/hello HTTP/1.1\r\nHost: {0}\r\nProxy-Connection: close\r\nConnection: close\r\nProxy-Authorization: Basic YWxpY2U6c2VjcmV0\r\n\r\n",
                fixture.allowed
            )
        );
        assert_eq!(
            heads[1],
            format!(
                "CONNECT {0} HTTP/1.1\r\nHost: {0}\r\nProxy-Authorization: Basic YWxpY2U6c2VjcmV0\r\n\r\n",
                fixture.allowed
            )
        );
    }

    #[tokio::test]
    async fn start_check_tells_if_the_operator_proxy_denies_private_addresses() {
        let (strict, strict_heads) = recording_proxy("403 Forbidden").await;
        let (open, _) = recording_proxy("503 Service Unavailable").await;
        let parse = |addr: SocketAddr| Upstream::parse(&format!("http://{}", addr), "").unwrap();

        assert_eq!(parse(strict).denies_private_addresses().await, Some(true));
        assert_eq!(parse(open).denies_private_addresses().await, Some(false));
        assert!(strict_heads.lock()[0].starts_with("GET http://127.0.0.1/ HTTP/1.1\r\n"));

        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        assert_eq!(parse(closed).denies_private_addresses().await, None);
        assert!(!Upstream::parse("socks5://127.0.0.1:1080", "").unwrap().resolves_names());
    }

    #[test]
    fn proxy_url_gives_the_kind_host_and_port() {
        let parse = |url: &str| {
            let upstream = Upstream::parse(url, "").unwrap();
            (upstream.kind, upstream.host, upstream.port)
        };

        assert_eq!(parse("http://proxy.example.com:3128"), (ProxyKind::Http, "proxy.example.com".to_string(), 3128));
        assert_eq!(parse("http://proxy.example.com"), (ProxyKind::Http, "proxy.example.com".to_string(), 80));
        assert_eq!(parse("https://proxy.example.com"), (ProxyKind::Https, "proxy.example.com".to_string(), 443));
        assert_eq!(parse("socks5://10.0.0.9"), (ProxyKind::Socks5, "10.0.0.9".to_string(), 1080));
        assert_eq!(parse("socks5h://proxy.example.com:9050"), (ProxyKind::Socks5, "proxy.example.com".to_string(), 9050));
        assert_eq!(parse("socks://proxy.example.com:1081"), (ProxyKind::Socks5, "proxy.example.com".to_string(), 1081));
        assert_eq!(parse("socks4://proxy.example.com"), (ProxyKind::Socks4, "proxy.example.com".to_string(), 1080));
        assert_eq!(parse("socks4a://proxy.example.com"), (ProxyKind::Socks4a, "proxy.example.com".to_string(), 1080));
        assert!(Upstream::parse("ftp://proxy.example.com", "").is_none());
        assert!(Upstream::parse("not a url", "").is_none());
    }

    async fn read_until_zero(stream: &mut TcpStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.unwrap();
            if byte[0] == 0 {
                return bytes;
            }
            bytes.push(byte[0]);
        }
    }

    async fn socks_target(client: &mut TcpStream) -> String {
        let mut version = [0u8; 1];
        client.read_exact(&mut version).await.unwrap();

        if version[0] == 5 {
            let mut count = [0u8; 1];
            client.read_exact(&mut count).await.unwrap();
            let mut methods = vec![0u8; usize::from(count[0])];
            client.read_exact(&mut methods).await.unwrap();

            let mut login = String::new();
            if methods.contains(&2) {
                client.write_all(&[5, 2]).await.unwrap();
                let mut head = [0u8; 2];
                client.read_exact(&mut head).await.unwrap();
                let mut user = vec![0u8; usize::from(head[1])];
                client.read_exact(&mut user).await.unwrap();
                let mut length = [0u8; 1];
                client.read_exact(&mut length).await.unwrap();
                let mut password = vec![0u8; usize::from(length[0])];
                client.read_exact(&mut password).await.unwrap();
                client.write_all(&[1, 0]).await.unwrap();
                login = format!(
                    "{}:{}@",
                    String::from_utf8(user).unwrap(),
                    String::from_utf8(password).unwrap()
                );
            } else {
                client.write_all(&[5, 0]).await.unwrap();
            }

            let mut head = [0u8; 4];
            client.read_exact(&mut head).await.unwrap();
            let host = match head[3] {
                1 => {
                    let mut ip = [0u8; 4];
                    client.read_exact(&mut ip).await.unwrap();
                    Ipv4Addr::from(ip).to_string()
                }
                3 => {
                    let mut length = [0u8; 1];
                    client.read_exact(&mut length).await.unwrap();
                    let mut name = vec![0u8; usize::from(length[0])];
                    client.read_exact(&mut name).await.unwrap();
                    format!("name {}", String::from_utf8(name).unwrap())
                }
                _ => panic!("the test server has no IPv6"),
            };
            let mut port = [0u8; 2];
            client.read_exact(&mut port).await.unwrap();
            client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            return format!("{}{}:{}", login, host, u16::from_be_bytes(port));
        }

        let mut head = [0u8; 7];
        client.read_exact(&mut head).await.unwrap();
        let port = u16::from_be_bytes([head[1], head[2]]);
        let user = String::from_utf8(read_until_zero(client).await).unwrap();
        let login = if user.is_empty() { String::new() } else { format!("{}@", user) };
        let host = Ipv4Addr::new(head[3], head[4], head[5], head[6]).to_string();
        client.write_all(&[0, 0x5a, 0, 0, 0, 0, 0, 0]).await.unwrap();
        format!("{}{}:{}", login, host, port)
    }

    async fn socks_server(targets: Arc<parking_lot::Mutex<Vec<String>>>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let targets = targets.clone();
                tokio::spawn(async move {
                    let target = socks_target(&mut client).await;
                    targets.lock().push(target.clone());
                    let address = target.rsplit('@').next().unwrap().to_string();
                    let mut remote = TcpStream::connect(address).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn request_goes_through_a_socks_proxy_after_the_check() {
        let fixture = fixture().await;
        let security = Arc::new(SecurityService::new(Config {
            allow_private_networks: vec!["127.0.0.1/32".to_string(), "::1/128".to_string()],
            ..Config::default()
        }));

        for (scheme, login) in [
            ("socks5://", ""),
            ("socks5://alice:secret@", "alice:secret@"),
            ("socks4://", ""),
            ("socks4://alice@", "alice@"),
            ("socks4a://", ""),
        ] {
            let targets = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let socks = socks_server(targets.clone()).await;
            let operator = Upstream::parse(&format!("{}{}", scheme, socks), "").unwrap();
            let front = EgressProxy::start(security.clone(), Some(operator)).await.unwrap();
            let port = fixture.allowed.port();

            let mut stream = TcpStream::connect(front.addr).await.unwrap();
            let request = format!("GET http://localhost:{0}/hello HTTP/1.1\r\nHost: localhost:{0}\r\n\r\n", port);
            let response = exchange(&mut stream, &request).await;
            assert!(response.ends_with("hello from the site"), "{}: {}", scheme, response);

            let mut stream = TcpStream::connect(front.addr).await.unwrap();
            let request = format!("CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n\r\n", fixture.allowed);
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut established = [0u8; 39];
            stream.read_exact(&mut established).await.unwrap();
            let request = format!("GET /hello HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", fixture.allowed);
            let response = exchange(&mut stream, &request).await;
            assert!(response.ends_with("hello from the site"), "{}: {}", scheme, response);

            let mut stream = TcpStream::connect(front.addr).await.unwrap();
            let request = format!("GET http://{0}/hello HTTP/1.1\r\nHost: {0}\r\n\r\n", fixture.private);
            assert_eq!(exchange(&mut stream, &request).await, "", "{}", scheme);

            let checked_address = format!("{}127.0.0.1:{}", login, port);
            assert_eq!(
                *targets.lock(),
                vec![checked_address.clone(), checked_address],
                "{}",
                scheme
            );
        }
        assert_eq!(fixture.private_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn request_that_is_not_a_proxy_request_is_rejected() {
        let fixture = fixture().await;

        let response = through_proxy(&fixture, "GET /hello HTTP/1.1\r\nHost: example.com\r\n\r\n").await;

        assert!(response.starts_with("HTTP/1.1 400"), "{}", response);
    }
}
