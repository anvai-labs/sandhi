//! Test support: read a client's first ClientHello and name the key-exchange groups it
//! offered key shares for.
//!
//! Tests use it to assert what Sandhi's production HTTP clients offer, straight from the
//! wire. It needs no certificate, trust store or TLS server, so it works for every client
//! constructor, blocking ones included. The listener is a plain blocking socket on its own
//! thread, with a bound on the accept and on every read: a client that never connects, or
//! sends less than a ClientHello, fails the test instead of hanging it, and says why. The
//! clients under test honor the proxy environment, and nothing here predicts the proxy
//! matcher: a proxy that intercepts surfaces as the listener's reason once the bound passes.
//! Nothing here is compiled outside `cfg(test)`.

use std::io::Read;
use std::net::SocketAddr;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);

/// The first key share every Sandhi client offers.
pub(crate) const HYBRID: &str = "X25519MLKEM768";

/// Bind a listener. Its thread reads one ClientHello, names the groups the client offered
/// key shares for in order, and closes the connection without a handshake.
pub(crate) fn offered_key_shares_on_a_thread() -> (
    SocketAddr,
    std::thread::JoinHandle<Result<Vec<String>, String>>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let reader = std::thread::spawn(move || read_one_client_hello(listener));
    (address, reader)
}

/// Join the listener's thread. A listener that read no ClientHello fails the test with its
/// reason. Only the proxy crate drives blocking clients.
#[allow(dead_code)]
pub(crate) fn join_reader(
    reader: std::thread::JoinHandle<Result<Vec<String>, String>>,
) -> Vec<String> {
    reader
        .join()
        .unwrap_or_else(|_| panic!("the listener's thread panicked"))
        .unwrap_or_else(|reason| panic!("{reason}"))
}

/// The same for an async test: the listener's thread is joined off the async workers. The
/// binaries compile this file too and have no async caller there.
#[allow(dead_code)]
pub(crate) async fn offered_key_shares(
) -> (SocketAddr, impl std::future::Future<Output = Vec<String>>) {
    let (address, reader) = offered_key_shares_on_a_thread();
    let read = tokio::task::spawn_blocking(move || {
        reader
            .join()
            .unwrap_or_else(|_| Err("the listener's thread panicked".to_string()))
    });
    (address, async move {
        match read.await {
            Ok(Ok(offered)) => offered,
            Ok(Err(reason)) => panic!("{reason}"),
            Err(_) => panic!("the listener task panicked"),
        }
    })
}

/// Assert that `offered` leads with the hybrid post-quantum group.
pub(crate) fn assert_hybrid_first(offered: &[String]) {
    assert_eq!(
        offered.first().map(String::as_str),
        Some(HYBRID),
        "offered, in order: {offered:?}"
    );
}

fn read_one_client_hello(listener: std::net::TcpListener) -> Result<Vec<String>, String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("the listener: {error}"))?;
    let deadline = std::time::Instant::now() + BOUND;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "no client connected within {BOUND:?}; if a proxy is set for HTTPS, the client may have sent its request there: 127.0.0.1 must be exempted in NO_PROXY, and `*` does not exempt an address"
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(format!("accept: {error}")),
        }
    };
    stream
        .set_nonblocking(false)
        .map_err(|error| format!("a blocking stream: {error}"))?;
    stream
        .set_read_timeout(Some(BOUND))
        .map_err(|error| format!("a read timeout: {error}"))?;
    let mut handshake = Vec::new();
    let mut record = [0u8; 5];
    let mut fragment = vec![0u8; 16 * 1024];
    loop {
        stream.read_exact(&mut record).map_err(|error| {
            format!("the client sent no complete ClientHello within {BOUND:?}: {error}")
        })?;
        let length = usize::from(u16::from_be_bytes([record[3], record[4]]));
        if length > fragment.len() {
            return Err(format!("a record of {length} bytes"));
        }
        stream
            .read_exact(&mut fragment[..length])
            .map_err(|error| format!("a truncated record: {error}"))?;
        if record[0] == 22 {
            handshake.extend_from_slice(&fragment[..length]);
        }
        if handshake.len() >= 4 {
            let message = 4
                + ((usize::from(handshake[1]) << 16)
                    | (usize::from(handshake[2]) << 8)
                    | usize::from(handshake[3]));
            if handshake.len() >= message {
                handshake.truncate(message);
                break;
            }
        }
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        key_share_groups(&handshake)
    }))
    .map_err(|_| "the ClientHello could not be parsed".to_string())
}

/// The named groups of the `key_share` entries in a ClientHello handshake message.
fn key_share_groups(handshake: &[u8]) -> Vec<String> {
    struct Cursor<'a> {
        bytes: &'a [u8],
        at: usize,
    }
    impl<'a> Cursor<'a> {
        fn take(&mut self, count: usize) -> &'a [u8] {
            let slice = &self.bytes[self.at..self.at + count];
            self.at += count;
            slice
        }
        fn byte(&mut self) -> usize {
            usize::from(self.take(1)[0])
        }
        fn short(&mut self) -> usize {
            let bytes: [u8; 2] = self.take(2).try_into().expect("two bytes");
            usize::from(u16::from_be_bytes(bytes))
        }
    }

    let mut cursor = Cursor {
        bytes: handshake,
        at: 0,
    };
    let _handshake_type = cursor.byte();
    let _handshake_length = cursor.take(3);
    let _legacy_version = cursor.short();
    let _random = cursor.take(32);
    let session = cursor.byte();
    cursor.take(session);
    let cipher_suites = cursor.short();
    cursor.take(cipher_suites);
    let compression = cursor.byte();
    cursor.take(compression);
    let extensions = cursor.short();
    let end = cursor.at + extensions;
    while cursor.at < end {
        let kind = cursor.short();
        let length = cursor.short();
        let body = cursor.take(length);
        if kind == 0x0033 {
            let list = usize::from(u16::from_be_bytes([body[0], body[1]]));
            let mut groups = Vec::new();
            let mut at = 2;
            while at + 4 <= 2 + list && at + 4 <= body.len() {
                let group = u16::from_be_bytes([body[at], body[at + 1]]);
                let key_length = usize::from(u16::from_be_bytes([body[at + 2], body[at + 3]]));
                groups.push(group_name(group));
                at += 4 + key_length;
            }
            return groups;
        }
    }
    Vec::new()
}

fn group_name(group: u16) -> String {
    match group {
        0x11ec => HYBRID.to_string(),
        0x0018 => "secp384r1".to_string(),
        0x001d => "X25519".to_string(),
        0x0017 => "secp256r1".to_string(),
        other => format!("unknown (0x{other:04x})"),
    }
}
