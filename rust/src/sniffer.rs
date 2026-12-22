// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Sniffed packets (ZEP v2) served to one TCP client at a time: while a
//! client is connected the listening socket is closed and the other
//! connections are refused, it is opened again when the client leaves

use std::io::Read;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::print_error;

pub const SNIFFER_PORT: u16 = 30000;

#[derive(Default)]
struct Client {
    stream: Option<TcpStream>,
    dropped: u64,
}

pub struct SnifferServer {
    client: Mutex<Client>,
}

impl SnifferServer {
    /// Listen on `port`; None after an error message if it can't
    pub fn start(port: u16) -> Option<Arc<SnifferServer>> {
        let listener = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(_) => {
                print_error("error bind failed\n");
                return None;
            }
        };
        let server = Arc::new(SnifferServer {
            client: Mutex::new(Client::default()),
        });
        let s = server.clone();
        thread::spawn(move || s.run(port, Some(listener)));
        Some(server)
    }

    fn run(&self, port: u16, mut listener: Option<TcpListener>) {
        loop {
            let l = match listener.take() {
                Some(l) => l,
                None => match TcpListener::bind(("0.0.0.0", port)) {
                    Ok(l) => l,
                    Err(_) => {
                        print_error("error bind failed\n");
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                },
            };
            let stream = match l.accept() {
                Ok((s, _)) => s,
                Err(_) => {
                    print_error("error accept failed\n");
                    listener = Some(l);
                    continue;
                }
            };
            // the next connections are refused until this client leaves
            drop(l);
            let mut reader = match stream.try_clone() {
                Ok(r) => r,
                Err(_) => continue,
            };
            {
                let mut c = self.client.lock().unwrap();
                c.stream = Some(stream);
                c.dropped = 0;
            }
            // what the client sends is discarded
            let mut buf = [0u8; 256];
            while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
            let mut c = self.client.lock().unwrap();
            c.stream = None;
            if c.dropped != 0 {
                print_error(&format!(
                    "sniffer: {} packets dropped, client too slow\n",
                    c.dropped
                ));
            }
        }
    }

    /// Never blocks: a packet that doesn't fit in the socket buffer is
    /// dropped, a packet sent in part disconnects the client (it would cut
    /// the ZEP stream)
    pub fn send_packet(&self, data: &[u8]) {
        let mut c = self.client.lock().unwrap();
        let Some(stream) = &c.stream else { return };
        // SAFETY: valid fd and buffer
        let ret = unsafe {
            libc::send(
                stream.as_raw_fd(),
                data.as_ptr() as *const libc::c_void,
                data.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if ret == -1 && (errno == libc::EAGAIN || errno == libc::EWOULDBLOCK) {
            c.dropped += 1;
        } else if ret == -1 || ret as usize != data.len() {
            if ret != -1 {
                print_error("sniffer: client too slow, disconnected\n");
            }
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::time::Instant;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// A server and its port: one of this process and test, below 32768 (the
    /// outgoing connections of the machine have the ones above)
    pub(crate) fn server() -> (u16, Arc<SnifferServer>) {
        static NEXT: AtomicU16 = AtomicU16::new(0);
        let first = (std::process::id() % 100) as u16 * 10;
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            assert!(n < 1000, "no free port");
            let port = 31000 + (first + n) % 1000;
            if let Some(server) = SnifferServer::start(port) {
                return (port, server);
            }
        }
    }

    /// A client, once the server took it
    pub(crate) fn client(port: u16, server: &SnifferServer) -> TcpStream {
        let start = Instant::now();
        let client = loop {
            if let Ok(client) = TcpStream::connect(("127.0.0.1", port)) {
                break client;
            }
            assert!(start.elapsed() < TIMEOUT, "the server does not listen");
            thread::sleep(Duration::from_millis(10));
        };
        while server.client.lock().unwrap().stream.is_none() {
            assert!(start.elapsed() < TIMEOUT, "client not taken");
            thread::sleep(Duration::from_millis(1));
        }
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        client
    }

    #[test]
    fn one_client_at_a_time() {
        let (port, server) = server();
        let mut c1 = client(port, &server);
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        server.send_packet(b"EX\x02packet");
        let mut buf = [0u8; 9];
        c1.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"EX\x02packet");
        drop(c1);
        // served again once the server saw it leave
        while server.client.lock().unwrap().stream.is_some() {
            thread::sleep(Duration::from_millis(1));
        }
        client(port, &server);
    }

    #[test]
    fn port_in_use() {
        let (port, _server) = server();
        assert!(SnifferServer::start(port).is_none());
    }

    #[test]
    fn port_taken_while_a_client_is_served() {
        let (port, server) = server();
        let c1 = client(port, &server);
        let other = TcpListener::bind(("0.0.0.0", port)).unwrap();
        drop(c1);
        thread::sleep(Duration::from_millis(300));
        drop(other);
        // it tries again each second
        client(port, &server);
    }

    #[test]
    fn slow_client() {
        let (port, server) = server();
        let mut slow = client(port, &server);
        // it reads nothing: the packets it has no room for are dropped, or
        // it is disconnected when one is cut; the server never waits
        let packet = |n: u32| [n; 25].map(u32::to_le_bytes).concat();
        let start = Instant::now();
        let mut sent = 0;
        while server.client.lock().unwrap().dropped < 10 && sent < 1_000_000 {
            server.send_packet(&packet(sent));
            sent += 1;
            if server.client.lock().unwrap().stream.is_none() {
                break;
            }
        }
        assert!(sent < 1_000_000, "nothing dropped");
        assert!(start.elapsed() < TIMEOUT, "{:?}", start.elapsed());
        // what it gets is whole packets, but the last one if it was cut
        drop(server);
        slow.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut got = Vec::new();
        let _ = slow.read_to_end(&mut got);
        let packets = got.as_chunks::<100>().0;
        assert!(packets.len() > 10);
        let numbers = packets.iter().map(|bytes| {
            let n = u32::from_le_bytes(*bytes.first_chunk().unwrap());
            assert_eq!(bytes[..], packet(n), "cut or mixed");
            n
        });
        assert!(numbers.is_sorted());
    }

    #[test]
    fn client_without_room() {
        let (port, server) = server();
        let slow = client(port, &server);
        let fill = || {
            let c = server.client.lock().unwrap();
            let fd = c.stream.as_ref().unwrap().as_raw_fd();
            let bytes = [0u8; 4096];
            let mut filled = false;
            // SAFETY: open socket, valid buffer
            while unsafe { libc::send(fd, bytes.as_ptr().cast(), 4096, libc::MSG_DONTWAIT) } > 0 {
                filled = true;
            }
            filled
        };
        // the system still moves bytes to the client for a while
        while fill() {
            thread::sleep(Duration::from_millis(50));
        }
        for _ in 0..3 {
            server.send_packet(b"EX\x02packet");
        }
        let c = server.client.lock().unwrap();
        assert_eq!(c.dropped, 3);
        assert!(c.stream.is_some(), "disconnected");
        drop(slow);
    }
}
