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
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn one_client_at_a_time() {
        // a port of this process, below 32768: the outgoing connections of
        // the machine have the ones above
        let first = (std::process::id() % 1000) as u16;
        let (port, server) = (0..1000)
            .map(|n| 31000 + (first + n) % 1000)
            .find_map(|port| Some((port, SnifferServer::start(port)?)))
            .expect("no free port");
        let mut c1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // wait for the server to take the client
        for _ in 0..100 {
            if server.client.lock().unwrap().stream.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        server.send_packet(b"EX\x02packet");
        let mut buf = [0u8; 9];
        c1.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"EX\x02packet");
        drop(c1);
        let mut ok = false;
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(20));
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                ok = true;
                break;
            }
        }
        assert!(ok, "server did not listen again");
    }
}
