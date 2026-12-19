//! The accept loop shared by the TCP output servers (SBS, Beast, NMEA).
//! Each server must end when the message bus closes: the engine awaits
//! every output task at shutdown, so a server left parked in `accept()`
//! keeps the process alive after Ctrl-C / SIGTERM until it is killed.

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{self, error::RecvError};
use xng_types::Message;

/// Wait for the next client, or for the bus to close. Returns `None` once
/// every sender is gone, so the server can return. `bus` is the server's
/// own receiver: what it reads here is thrown away, since each client
/// reads from its own `resubscribe`d receiver.
pub(crate) async fn accept_or_closed(
    listener: &TcpListener,
    bus: &mut broadcast::Receiver<Arc<Message>>,
) -> Option<std::io::Result<(TcpStream, SocketAddr)>> {
    loop {
        // Both branches are cancel-safe: a lost race drops nothing.
        tokio::select! {
            accepted = listener.accept() => return Some(accepted),
            r = bus.recv() => {
                if let Err(RecvError::Closed) = r {
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const LIMIT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn returns_none_when_the_bus_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, mut rx) = broadcast::channel::<Arc<Message>>(4);
        drop(tx);
        let got = tokio::time::timeout(LIMIT, accept_or_closed(&listener, &mut rx)).await.unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn accepts_a_client_while_the_bus_is_open() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_tx, mut rx) = broadcast::channel::<Arc<Message>>(4);
        let _client = TcpStream::connect(addr).await.unwrap();
        let got = tokio::time::timeout(LIMIT, accept_or_closed(&listener, &mut rx)).await.unwrap();
        assert!(got.unwrap().is_ok());
    }

    /// The servers themselves end once the bus closes, client or not.
    #[tokio::test]
    async fn servers_end_when_the_bus_closes() {
        let addr = || "127.0.0.1:0".to_string();
        let (tx, rx) = broadcast::channel::<Arc<Message>>(4);
        let sbs = tokio::spawn(crate::outputs::sbs::run(rx.resubscribe(), addr()));
        let beast = tokio::spawn(crate::outputs::beast::run(rx.resubscribe(), addr()));
        let nmea = tokio::spawn(crate::outputs::nmea_tcp::run(rx, addr(), false));
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(tx);
        for task in [sbs, beast, nmea] {
            tokio::time::timeout(LIMIT, task).await.expect("server still running").unwrap().unwrap();
        }
    }
}
