//! v3 273: the controller-side SOCKS5 front end of a forward tunnel.
//!
//! A local SOCKS5 listener (RFC 1928 CONNECT plus RFC 1929 username/password
//! auth) whose every accepted connection becomes one mux channel carrying its
//! own target — no per-connection login, no hole punching per dial. The data
//! plane itself is the existing multiplexed tunnel (`port_forward_mux`).
//!
//! This module only speaks SOCKS: it drives the handshake, parses the target
//! and hands the raw socket to a resolver closure, which owns everything that
//! follows — writing the SOCKS reply and bridging the socket with whatever
//! carries the bytes (a mux channel in the product, an echo stream in tests).
//!
//! Deliberately minimal: the subset real clients use — greeting (\x05),
//! no-auth or username/password auth, then CONNECT to an IPv4/IPv6/domain
//! target. BIND and UDP ASSOCIATE are refused inline.

use hbb_common::{
    log,
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    },
    ResultType,
};

pub struct Socks5Config {
    /// Where to listen, e.g. "127.0.0.1:1080".
    pub bind: String,
    /// RFC 1929 credentials; both empty = no-auth mode.
    pub username: String,
    pub password: String,
}

pub struct Socks5Server {
    config: Socks5Config,
}

impl Socks5Server {
    pub fn new(config: Socks5Config) -> Self {
        Self { config }
    }

    /// Bind the listener. Split from `run` so callers can surface port
    /// conflicts before spawning the accept loop.
    pub async fn bind(&self) -> ResultType<TcpListener> {
        let listener = TcpListener::bind(&self.config.bind).await?;
        log::info!("socks5: listening on {}", self.config.bind);
        Ok(listener)
    }

    /// Run until the stop channel fires. `resolve` receives the raw client
    /// socket and the parsed target; it replies on the socket and bridges
    /// it with the data plane. Each resolve runs on its own task: one
    /// client's bridge must not block the next connection's accept, and a
    /// resolver that does nothing (or only drops the socket) simply cuts
    /// that one client off.
    pub async fn run<F, Fut>(self, mut resolve: F, stop: mpsc::Receiver<()>) -> ResultType<()>
    where
        F: FnMut(TcpStream, String, u16) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = self.bind().await?;
        self.run_with_listener(listener, resolve, stop).await
    }

    /// Serve an already-bound listener until the stop channel fires
    /// (see `run` for the contract).
    pub async fn run_with_listener<F, Fut>(
        self,
        listener: TcpListener,
        mut resolve: F,
        mut stop: mpsc::Receiver<()>,
    ) -> ResultType<()>
    where
        F: FnMut(TcpStream, String, u16) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        loop {
            tokio::select! {
                _ = stop.recv() => {
                    log::info!("socks5: stopping");
                    return Ok(());
                }
                accepted = listener.accept() => {
                    let (socket, peer) = accepted?;
                    match handshake(socket, self.config_of()).await {
                        Ok(Some((socket, host, port))) => {
                            log::debug!("socks5: {} -> {}:{}", peer, host, port);
                            let fut = resolve(socket, host, port);
                            tokio::spawn(fut);
                        }
                        Ok(None) => {} // answered and dropped inside the handshake
                        Err(e) => log::debug!("socks5: handshake with {} failed: {}", peer, e),
                    }
                }
            }
        }
    }

    /// The handshake borrows the config; a small clone-free view of it.
    fn config_of(&self) -> &Socks5Config {
        &self.config
    }
}

/// The SOCKS success reply every mainstream client accepts (BND = zeroes).
pub const REPLY_SUCCEEDED: [u8; 10] = [0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
/// Reply for a tunnel that could not take the channel.
pub const REPLY_HOST_UNREACHABLE: [u8; 10] = [0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0];

/// Drives greeting + auth + request. `Ok(None)` means the client was answered
/// and dropped inside (not SOCKS5, auth failure, unsupported command);
/// `Err` a broken peer. On success the socket sits exactly on the client's
/// first payload byte.
async fn handshake(
    mut socket: TcpStream,
    config: &Socks5Config,
) -> ResultType<Option<(TcpStream, String, u16)>> {
    // ---- greeting ----
    let mut head = [0u8; 2];
    socket.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Ok(None);
    }
    let nmethods = head[1] as usize;
    if nmethods == 0 || nmethods > 16 {
        return Ok(None);
    }
    let mut methods = vec![0u8; nmethods];
    socket.read_exact(&mut methods).await?;
    let has_noauth = methods.contains(&0x00);
    let has_userpass = methods.contains(&0x02);
    let auth_required = !config.username.is_empty() || !config.password.is_empty();
    if auth_required {
        if !has_userpass {
            let _ = socket.write_all(&[0x05, 0xFF]).await; // no acceptable methods
            return Ok(None);
        }
        let _ = socket.write_all(&[0x05, 0x02]).await;
        // RFC 1929: VER(0x01) ULEN UNAME PLEN PASSWD — the version byte first.
        let mut ver = [0u8; 1];
        socket.read_exact(&mut ver).await?;
        let mut ulen = [0u8; 1];
        socket.read_exact(&mut ulen).await?;
        if ulen[0] as usize > 64 {
            return Ok(None);
        }
        let mut user = vec![0u8; ulen[0] as usize];
        socket.read_exact(&mut user).await?;
        let mut plen = [0u8; 1];
        socket.read_exact(&mut plen).await?;
        if plen[0] as usize > 64 {
            return Ok(None);
        }
        let mut pass = vec![0u8; plen[0] as usize];
        socket.read_exact(&mut pass).await?;
        let ok = user == config.username.as_bytes() && pass == config.password.as_bytes();
        let _ = socket.write_all(&[0x01, if ok { 0x00 } else { 0x01 }]).await;
        if !ok {
            log::warn!("socks5: auth failed");
            return Ok(None);
        }
    } else if !has_noauth {
        let _ = socket.write_all(&[0x05, 0xFF]).await;
        return Ok(None);
    } else {
        let _ = socket.write_all(&[0x05, 0x00]).await;
    }
    // ---- request ----
    let mut req = [0u8; 4];
    socket.read_exact(&mut req).await?;
    if req[0] != 0x05 {
        return Ok(None);
    }
    if req[1] != 0x01 {
        // CONNECT only. Drain the rest of the request (address + port)
        // before answering: dropping a socket with unread data makes the
        // peer see a reset instead of our reply (RST on Windows).
        drain_addr_port(&mut socket, req[3]).await?;
        let _ = socket
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await; // command not supported
        return Ok(None);
    }
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            socket.read_exact(&mut a).await?;
            std::net::Ipv4Addr::from(a).to_string()
        }
        0x03 => {
            let mut l = [0u8; 1];
            socket.read_exact(&mut l).await?;
            if l[0] as usize > 253 {
                return Ok(None);
            }
            let mut h = vec![0u8; l[0] as usize];
            socket.read_exact(&mut h).await?;
            match String::from_utf8(h) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        0x04 => {
            let mut a = [0u8; 16];
            socket.read_exact(&mut a).await?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        _ => return Ok(None),
    };
    let mut p = [0u8; 2];
    socket.read_exact(&mut p).await?;
    let port = u16::from_be_bytes(p);
    if port == 0 {
        return Ok(None);
    }
    Ok(Some((socket, host, port)))
}

/// Consumes the address + port bytes of a request we are refusing, so the
/// socket closes with an empty receive buffer and the reply is what the
/// peer sees, not a reset.
async fn drain_addr_port(socket: &mut TcpStream, atyp: u8) -> ResultType<()> {
    match atyp {
        0x01 => {
            let mut a = [0u8; 4];
            socket.read_exact(&mut a).await?;
        }
        0x03 => {
            let mut l = [0u8; 1];
            socket.read_exact(&mut l).await?;
            if l[0] as usize > 253 {
                return Ok(());
            }
            let mut h = vec![0u8; l[0] as usize];
            socket.read_exact(&mut h).await?;
        }
        0x04 => {
            let mut a = [0u8; 16];
            socket.read_exact(&mut a).await?;
        }
        _ => return Ok(()),
    }
    let mut p = [0u8; 2];
    socket.read_exact(&mut p).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A plain local echo server standing in for the tunnel's far end.
    async fn echo_server() -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    struct Fixture {
        port: u16,
        stop: mpsc::Sender<()>,
    }

    /// A server whose resolver bridges the socket with the echo server, and
    /// records every (host, port) it was asked for.
    async fn fixture(auth: Option<(&'static str, &'static str)>) -> (Fixture, std::sync::Arc<std::sync::Mutex<Vec<(String, u16)>>>) {
        let echo = echo_server().await;
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let cfg = Socks5Config {
            bind: format!("127.0.0.1:{}", port),
            username: auth.map(|a| a.0.to_owned()).unwrap_or_default(),
            password: auth.map(|a| a.1.to_owned()).unwrap_or_default(),
        };
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let resolve = move |mut socket: TcpStream, host: String, port: u16| {
            let echo = echo.clone();
            let seen = seen2.clone();
            Box::pin(async move {
                let _ = seen.lock().unwrap().push((host.clone(), port));
                let Ok(mut up) = TcpStream::connect(&echo).await else {
                    let _ = socket.write_all(&REPLY_HOST_UNREACHABLE).await;
                    return;
                };
                // The two sockets outlive this future only inside the spawned
                // pump tasks; reply before splitting into owned halves.
                let _ = socket.write_all(&REPLY_SUCCEEDED).await;
                let (mut sr, mut uw) = socket.into_split();
                let (mut ur, mut sw) = up.into_split();
                let a = tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match sr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if uw.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                let b = tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match ur.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if sw.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                let _ = tokio::join!(a, b);
            })
        };        tokio::spawn(Socks5Server::new(cfg).run(resolve, stop_rx));
        (Fixture { port, stop: stop_tx }, seen)
    }

    struct Client {
        s: TcpStream,
    }

    impl Client {
        async fn auth(port: u16, user: &str, pass: &str) -> Option<Client> {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let need = !user.is_empty();
            if need {
                s.write_all(&[0x05, 2, 0x00, 0x02]).await.unwrap();
            } else {
                s.write_all(&[0x05, 1, 0x00]).await.unwrap();
            }
            let mut m = [0u8; 2];
            s.read_exact(&mut m).await.unwrap();
            if m[1] == 0xFF {
                return None;
            }
            if m[1] == 0x02 {
                let mut auth = vec![0x01, user.len() as u8];
                auth.extend_from_slice(user.as_bytes());
                auth.push(pass.len() as u8);
                auth.extend_from_slice(pass.as_bytes());
                s.write_all(&auth).await.unwrap();
                let mut r = [0u8; 2];
                s.read_exact(&mut r).await.unwrap();
                if r[1] != 0x00 {
                    return None;
                }
            }
            Some(Client { s })
        }

        async fn connect(mut self, req: Vec<u8>) -> Option<TcpStream> {
            self.s.write_all(&req).await.unwrap();
            let mut rep = [0u8; 10];
            self.s.read_exact(&mut rep).await.unwrap();
            if rep[1] == 0x00 {
                Some(self.s)
            } else {
                None
            }
        }
    }

    fn domain_req(host: &str, port: u16) -> Vec<u8> {
        let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        req.extend_from_slice(host.as_bytes());
        req.extend_from_slice(&port.to_be_bytes());
        req
    }

    fn ipv4_req(port: u16) -> Vec<u8> {
        let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        req.extend_from_slice(&port.to_be_bytes());
        req
    }

    async fn assert_echo(mut s: TcpStream, payload: &[u8]) {
        use std::time::Duration;
        s.write_all(payload).await.unwrap();
        let mut buf = vec![0u8; payload.len()];
        let got = tokio::time::timeout(Duration::from_secs(3), s.read_exact(&mut buf)).await;
        assert!(matches!(&got, Ok(Ok(_)) if buf == payload), "echo failed");
    }

    #[test]
    fn noauth_domain_connect_and_echo() {
        rt().block_on(async {
            let (f, seen) = fixture(None).await;
            let c = Client::auth(f.port, "", "").await.unwrap();
            let s = c.connect(domain_req("echo.internal", 8080)).await.unwrap();
            assert_echo(s, b"ping").await;
            assert_eq!(
                *seen.lock().unwrap(),
                vec![("echo.internal".to_owned(), 8080)]
            );
            f.stop.send(()).await.ok();
        });
    }

    #[test]
    fn userpass_success_and_failure() {
        rt().block_on(async {
            let (f, _) = fixture(Some(("u1", "p1"))).await;
            let c = Client::auth(f.port, "u1", "p1").await;
            assert!(c.is_some(), "correct credentials must pass");
            let s = c.unwrap().connect(domain_req("a.b", 80)).await.unwrap();
            assert_echo(s, b"ok").await;
            let bad = Client::auth(f.port, "u1", "wrong").await;
            assert!(bad.is_none(), "wrong password must be refused");
            f.stop.send(()).await.ok();
        });
    }

    #[test]
    fn auth_required_rejects_noauth_only_clients() {
        rt().block_on(async {
            let (f, _) = fixture(Some(("u1", "p1"))).await;
            // A client that offers no username/password method.
            let mut s = TcpStream::connect(("127.0.0.1", f.port)).await.unwrap();
            s.write_all(&[0x05, 1, 0x00]).await.unwrap();
            let mut m = [0u8; 2];
            s.read_exact(&mut m).await.unwrap();
            assert_eq!(m[1], 0xFF, "server must answer no acceptable methods");
            f.stop.send(()).await.ok();
        });
    }

    #[test]
    fn ipv4_target_and_unsupported_command() {
        rt().block_on(async {
            let (f, _) = fixture(None).await;
            let c = Client::auth(f.port, "", "").await.unwrap();
            let s = c.connect(ipv4_req(9999)).await.unwrap();
            assert_echo(s, b"v4").await;
            // BIND must be refused with 0x07 without disturbing the listener.
            let c2 = Client::auth(f.port, "", "").await.unwrap();
            let _ = c2.connect(vec![0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 80]).await;
            let c3 = Client::auth(f.port, "", "").await.unwrap();
            let s3 = c3.connect(domain_req("after.bind", 443)).await.unwrap();
            assert_echo(s3, b"still up").await;
            f.stop.send(()).await.ok();
        });
    }
}
