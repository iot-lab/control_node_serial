// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Measures as JSON lines: files, one per stream, and the streaming socket
//! (a local Fluent Bit), with the consumption averaged over windows

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::net::ToSocketAddrs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use crate::numfmt::fmt_g;
use crate::print_error;
use crate::time::monotonic_s;

pub const STREAMS: [&str; 4] = ["consumption", "radio", "event", "sniffer"];
pub const CONSUMPTION: usize = 0;
pub const RADIO: usize = 1;
pub const EVENT: usize = 2;
pub const SNIFFER: usize = 3;

const LINE_MAX_LEN: usize = 256;
const NAME_MAX_LEN: usize = 32;
const FLUSH_PERIOD_S: i64 = 1;
const RECONNECT_PERIOD_S: i64 = 1;

pub fn stream_from_name(name: &str) -> Option<usize> {
    STREAMS.iter().position(|s| *s == name)
}

/// A line being formatted; dropped (empty) past LINE_MAX_LEN - 1 bytes
struct Line {
    buf: String,
    first_key: bool,
}

impl Line {
    fn begin(stream_key: bool, stream: usize, sec: u32, usec: u32) -> Line {
        let mut l = Line {
            buf: String::with_capacity(LINE_MAX_LEN),
            first_key: true,
        };
        l.buf.push('{');
        if stream_key {
            l.key("stream");
            let _ = write!(l.buf, "\"{}\"", STREAMS[stream]);
            l.key("time");
            let _ = write!(l.buf, "\"{sec}.{usec:06}\"");
        } else {
            l.key("timestamp_s");
            let _ = write!(l.buf, "{sec}");
            l.key("timestamp_us");
            let _ = write!(l.buf, "{usec}");
        }
        l
    }

    fn key(&mut self, key: &str) {
        if !self.first_key {
            self.buf.push(',');
        }
        self.buf.push('"');
        self.buf.push_str(key);
        self.buf.push_str("\":");
        self.first_key = false;
    }

    fn raw(&mut self, key: &str, value: &str) {
        self.key(key);
        self.buf.push_str(value);
    }

    /// NaN values (measure not done) are left out
    fn double(&mut self, key: &str, value: f64) {
        if !value.is_nan() {
            self.raw(key, &fmt_g(value, 9));
        }
    }

    /// Names are internal identifiers: keep [A-Za-z0-9_.-], replace the rest
    fn name(&mut self, key: &str, value: &str) {
        let name: String = value
            .bytes()
            .take(NAME_MAX_LEN - 1)
            .map(|c| {
                if c.is_ascii_alphanumeric() || b"_.-".contains(&c) {
                    c as char
                } else {
                    '_'
                }
            })
            .collect();
        self.raw(key, &format!("\"{name}\""));
    }

    fn end(mut self) -> String {
        self.buf.push_str("}\n");
        if self.buf.len() >= LINE_MAX_LEN {
            String::new()
        } else {
            self.buf
        }
    }
}

pub fn format_consumption(stream_key: bool, sec: u32, usec: u32, p: f64, v: f64, c: f64) -> String {
    format_consumption_min_max(stream_key, sec, usec, [p, v, c], [f64::NAN; 4])
}

/// `v` power, voltage, current; `mm` power min and max, current min and
/// max (PPK2 measures of several samples), NaN when not measured
pub fn format_consumption_min_max(
    stream_key: bool,
    sec: u32,
    usec: u32,
    v: [f64; 3],
    mm: [f64; 4],
) -> String {
    let mut l = Line::begin(stream_key, CONSUMPTION, sec, usec);
    l.double("power", v[0]);
    l.double("voltage", v[1]);
    l.double("current", v[2]);
    for (key, x) in ["power_min", "power_max", "current_min", "current_max"]
        .into_iter()
        .zip(mm)
    {
        l.double(key, x);
    }
    l.end()
}

pub fn format_radio(stream_key: bool, sec: u32, usec: u32, channel: u32, rssi: i32) -> String {
    let mut l = Line::begin(stream_key, RADIO, sec, usec);
    l.raw("channel", &channel.to_string());
    l.raw("rssi", &rssi.to_string());
    l.end()
}

#[allow(clippy::too_many_arguments)]
pub fn format_sniffer(
    stream_key: bool,
    sec: u32,
    usec: u32,
    channel: u32,
    rssi: i32,
    lqi: u32,
    crc_ok: bool,
    length: u32,
) -> String {
    let mut l = Line::begin(stream_key, SNIFFER, sec, usec);
    l.raw("channel", &channel.to_string());
    l.raw("rssi", &rssi.to_string());
    l.raw("lqi", &lqi.to_string());
    l.raw("crc_ok", if crc_ok { "true" } else { "false" });
    l.raw("length", &length.to_string());
    l.end()
}

pub fn format_event(stream_key: bool, sec: u32, usec: u32, value: u32, name: &str) -> String {
    let mut l = Line::begin(stream_key, EVENT, sec, usec);
    l.raw("value", &value.to_string());
    l.name("name", name);
    l.end()
}

/// Non blocking TCP socket, lines dropped when it can't take them
struct Socket {
    host: String,
    port: String,
    fd: Option<OwnedFd>,
    last_connect: i64,
}

impl Socket {
    fn parse(addr: &str) -> Option<Socket> {
        match addr.rfind(':') {
            Some(i) if i > 0 && i + 1 < addr.len() && i < 256 && addr.len() - i - 1 < 16 => {
                Some(Socket {
                    host: addr[..i].to_string(),
                    port: addr[i + 1..].to_string(),
                    fd: None,
                    last_connect: 0,
                })
            }
            Some(i) if i > 0 && i + 1 < addr.len() => {
                print_error(&format!("Streaming address too long '{addr}'\n"));
                None
            }
            _ => {
                print_error(&format!(
                    "Invalid streaming address '{addr}', expected host:port\n"
                ));
                None
            }
        }
    }

    fn connect(&mut self) {
        let now = monotonic_s();
        if self.last_connect != 0 && now - self.last_connect < RECONNECT_PERIOD_S {
            return;
        }
        self.last_connect = now;
        let port: u16 = match self.port.parse() {
            Ok(p) => p,
            Err(_) => {
                print_error(&format!(
                    "Streaming address {}:{}: Servname not supported\n",
                    self.host, self.port
                ));
                return;
            }
        };
        let addr = match (self.host.as_str(), port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.next())
        {
            Some(a) => a,
            None => {
                print_error(&format!(
                    "Streaming address {}:{}: Name or service not known\n",
                    self.host, self.port
                ));
                return;
            }
        };
        let family = if addr.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        // SAFETY: plain socket calls, the address buffers outlive them
        unsafe {
            let fd = libc::socket(family, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0);
            if fd < 0 {
                return;
            }
            let owned = OwnedFd::from_raw_fd(fd);
            let ret = match addr {
                std::net::SocketAddr::V4(a) => {
                    let sa = libc::sockaddr_in {
                        sin_family: libc::AF_INET as libc::sa_family_t,
                        sin_port: a.port().to_be(),
                        sin_addr: libc::in_addr {
                            s_addr: u32::from(*a.ip()).to_be(),
                        },
                        sin_zero: [0; 8],
                    };
                    libc::connect(
                        fd,
                        &sa as *const _ as *const libc::sockaddr,
                        std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                    )
                }
                std::net::SocketAddr::V6(a) => {
                    let sa = libc::sockaddr_in6 {
                        sin6_family: libc::AF_INET6 as libc::sa_family_t,
                        sin6_port: a.port().to_be(),
                        sin6_flowinfo: 0,
                        sin6_addr: libc::in6_addr {
                            s6_addr: a.ip().octets(),
                        },
                        sin6_scope_id: a.scope_id(),
                    };
                    libc::connect(
                        fd,
                        &sa as *const _ as *const libc::sockaddr,
                        std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                    )
                }
            };
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if ret == 0 || errno == libc::EINPROGRESS {
                self.fd = Some(owned);
            }
        }
    }

    fn send(&mut self, line: &str) {
        if self.fd.is_none() {
            self.connect();
        }
        let Some(fd) = &self.fd else { return };
        // SAFETY: valid fd and buffer
        let n = unsafe {
            libc::send(
                fd.as_raw_fd(),
                line.as_ptr() as *const libc::c_void,
                line.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if n == line.len() as isize {
            return;
        }
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if n == -1
            && (errno == libc::EAGAIN || errno == libc::EWOULDBLOCK || errno == libc::ENOTCONN)
        {
            return;
        }
        // partial line or connection error: restart on a clean connection
        self.fd = None;
    }
}

#[derive(Default)]
struct Window {
    pending: bool,
    window: u64,
    sum: [f64; 3],
    count: [u32; 3],
}

#[derive(Default)]
pub struct JsonOutputs {
    files: [Option<BufWriter<File>>; 4],
    last_flush: i64,
    socket: Option<Socket>,
    period_us: u64,
    window: Window,
}

impl JsonOutputs {
    /// Files of the streams and streaming socket; Err after an error
    /// message if one can't be started
    #[allow(clippy::result_unit_err)] // the error is printed
    pub fn start(
        paths: &[Option<String>; 4],
        socket_addr: Option<&str>,
        period_ms: u32,
    ) -> Result<JsonOutputs, ()> {
        let mut out = JsonOutputs::default();
        for (i, path) in paths.iter().enumerate() {
            if let Some(path) = path {
                match File::create(path) {
                    Ok(f) => out.files[i] = Some(BufWriter::with_capacity(4096, f)),
                    Err(e) => {
                        print_error(&format!(
                            "Could not open {} file {path}: {}\n",
                            STREAMS[i],
                            crate::outputs::strerror(&e)
                        ));
                        return Err(());
                    }
                }
            }
        }
        if let Some(addr) = socket_addr {
            let mut socket = Socket::parse(addr).ok_or(())?;
            out.period_us = period_ms as u64 * 1000;
            socket.connect();
            out.socket = Some(socket);
        }
        out.last_flush = monotonic_s();
        Ok(out)
    }

    pub fn has_file(&self, stream: usize) -> bool {
        self.files[stream].is_some()
    }

    pub fn streaming(&self) -> bool {
        self.socket.is_some()
    }

    fn output(&mut self, stream: usize, file_line: &str, stream_line: &str) {
        if let Some(f) = &mut self.files[stream]
            && !file_line.is_empty()
        {
            let _ = f.write_all(file_line.as_bytes());
            self.flush(false);
        }
        if let Some(socket) = &mut self.socket
            && !stream_line.is_empty()
        {
            socket.send(stream_line);
        }
    }

    fn flush(&mut self, force: bool) {
        let now = monotonic_s();
        if !force && now - self.last_flush < FLUSH_PERIOD_S {
            return;
        }
        self.last_flush = now;
        for f in self.files.iter_mut().flatten() {
            let _ = f.flush();
        }
    }

    pub fn consumption(&mut self, sec: u32, usec: u32, p: f64, v: f64, c: f64) {
        self.consumption_min_max(sec, usec, [p, v, c], [f64::NAN; 4]);
    }

    /// Consumption with the min and max of a PPK2 measure (not in the
    /// streamed windows, means only)
    pub fn consumption_min_max(&mut self, sec: u32, usec: u32, v: [f64; 3], mm: [f64; 4]) {
        let file_line = if self.has_file(CONSUMPTION) {
            format_consumption_min_max(false, sec, usec, v, mm)
        } else {
            String::new()
        };
        let stream_line = if self.streaming() && self.period_us == 0 {
            format_consumption_min_max(true, sec, usec, v, mm)
        } else {
            String::new()
        };
        self.output(CONSUMPTION, &file_line, &stream_line);
        if self.streaming() && self.period_us != 0 {
            self.stream_window(sec, usec, v);
        }
    }

    pub fn radio(&mut self, sec: u32, usec: u32, channel: u32, rssi: i32) {
        let file_line = if self.has_file(RADIO) {
            format_radio(false, sec, usec, channel, rssi)
        } else {
            String::new()
        };
        let stream_line = if self.streaming() {
            format_radio(true, sec, usec, channel, rssi)
        } else {
            String::new()
        };
        self.output(RADIO, &file_line, &stream_line);
    }

    /// Sniffer packets are written to the file only, not streamed
    #[allow(clippy::too_many_arguments)]
    pub fn sniffer(
        &mut self,
        sec: u32,
        usec: u32,
        channel: u32,
        rssi: i32,
        lqi: u32,
        crc_ok: bool,
        length: u32,
    ) {
        if self.has_file(SNIFFER) {
            let line = format_sniffer(false, sec, usec, channel, rssi, lqi, crc_ok, length);
            self.output(SNIFFER, &line, "");
        }
    }

    pub fn event(&mut self, sec: u32, usec: u32, value: u32, name: &str) {
        let file_line = if self.has_file(EVENT) {
            format_event(false, sec, usec, value, name)
        } else {
            String::new()
        };
        let stream_line = if self.streaming() {
            format_event(true, sec, usec, value, name)
        } else {
            String::new()
        };
        self.output(EVENT, &file_line, &stream_line);
    }

    /// Consumption averaged over windows of period_us aligned on the epoch,
    /// a window line has the window start time; sent when a measure of a
    /// later window arrives, and on stop
    fn stream_window(&mut self, sec: u32, usec: u32, values: [f64; 3]) {
        let window = (sec as u64 * 1_000_000 + usec as u64) / self.period_us;
        if self.window.pending && window != self.window.window {
            self.send_window();
        }
        self.window.pending = true;
        self.window.window = window;
        for (i, v) in values.iter().enumerate() {
            if !v.is_nan() {
                self.window.sum[i] += v;
                self.window.count[i] += 1;
            }
        }
    }

    fn send_window(&mut self) {
        if !self.window.pending {
            return;
        }
        let w = std::mem::take(&mut self.window);
        let mean: Vec<f64> = (0..3)
            .map(|i| {
                if w.count[i] != 0 {
                    w.sum[i] / w.count[i] as f64
                } else {
                    f64::NAN
                }
            })
            .collect();
        let start_us = w.window * self.period_us;
        let line = format_consumption(
            true,
            (start_us / 1_000_000) as u32,
            (start_us % 1_000_000) as u32,
            mean[0],
            mean[1],
            mean[2],
        );
        if let Some(socket) = &mut self.socket
            && !line.is_empty()
        {
            socket.send(&line);
        }
    }

    pub fn stop(&mut self) {
        if self.streaming() {
            self.send_window();
        }
        self.flush(true);
        self.files = Default::default();
        self.socket = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(
            format_consumption(false, 1712345678, 42, 0.25, 3.25, f64::NAN),
            "{\"timestamp_s\":1712345678,\"timestamp_us\":42,\"power\":0.25,\"voltage\":3.25}\n"
        );
        assert_eq!(
            format_radio(true, 1712345678, 42, 21, -42),
            "{\"stream\":\"radio\",\"time\":\"1712345678.000042\",\"channel\":21,\"rssi\":-42}\n"
        );
        assert_eq!(
            format_sniffer(false, 1, 2, 26, -37, 255, true, 24),
            "{\"timestamp_s\":1,\"timestamp_us\":2,\"channel\":26,\"rssi\":-37,\"lqi\":255,\"crc_ok\":true,\"length\":24}\n"
        );
        assert_eq!(
            format_event(false, 1, 2, 1, "gpio 1\"x"),
            "{\"timestamp_s\":1,\"timestamp_us\":2,\"value\":1,\"name\":\"gpio_1_x\"}\n"
        );
        assert_eq!(
            format_consumption(false, 1, 2, f64::NAN, f64::NAN, f64::NAN),
            "{\"timestamp_s\":1,\"timestamp_us\":2}\n"
        );
    }

    #[test]
    fn consumption_min_max_line() {
        assert_eq!(
            format_consumption_min_max(false, 1, 2, [1.0, 2.0, 0.5], [0.5, 2.0, 0.25, 1.0]),
            "{\"timestamp_s\":1,\"timestamp_us\":2,\"power\":1,\"voltage\":2,\"current\":0.5,\
             \"power_min\":0.5,\"power_max\":2,\"current_min\":0.25,\"current_max\":1}\n"
        );
    }

    #[test]
    fn files_and_windows() {
        let dir = std::env::temp_dir().join(format!("cns-json-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.jsonl").to_string_lossy().into_owned();
        let mut out = JsonOutputs::start(&[Some(path.clone()), None, None, None], None, 0).unwrap();
        out.consumption(1, 2, 0.5, f64::NAN, f64::NAN);
        out.radio(1, 2, 11, -3);
        out.stop();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"timestamp_s\":1,\"timestamp_us\":2,\"power\":0.5}\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut out = JsonOutputs::start(&Default::default(), Some(&addr), 100).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        out.consumption(10, 0, 1.0, f64::NAN, f64::NAN);
        out.consumption(10, 50_000, 3.0, f64::NAN, f64::NAN);
        out.consumption(10, 100_000, 5.0, f64::NAN, f64::NAN);
        out.stop();
        let mut got = String::new();
        std::io::Read::read_to_string(&mut peer, &mut got).unwrap();
        assert_eq!(
            got,
            "{\"stream\":\"consumption\",\"time\":\"10.000000\",\"power\":2}\n\
             {\"stream\":\"consumption\",\"time\":\"10.100000\",\"power\":5}\n"
        );
    }

    fn started(paths: [Option<String>; 4], socket: Option<&str>) -> bool {
        JsonOutputs::start(&paths, socket, 0).is_ok()
    }

    #[test]
    fn refused_at_start() {
        let long = format!("{}:1", "h".repeat(256));
        for address in ["host", "host:", ":24224", &long, "host:1234567890123456"] {
            assert!(!started(Default::default(), Some(address)), "{address}");
        }
        let path = Some("/nonexistent/r.jsonl".to_string());
        assert!(!started([None, path, None, None], None));
        // told, the files are written all the same
        for address in ["localhost:port", "no such host:24224", "224.0.0.1:24224"] {
            let mut out = JsonOutputs::start(&Default::default(), Some(address), 0).unwrap();
            assert!(out.socket.as_ref().unwrap().fd.is_none(), "{address}");
            out.radio(1, 2, 11, -3);
        }
    }

    #[test]
    fn line_too_long_left_out() {
        let line = |len: usize| {
            let mut l = Line::begin(false, EVENT, 1, 2);
            let used = "{\"timestamp_s\":1,\"timestamp_us\":2,\"x\":}\n".len();
            l.raw("x", &"1".repeat(len - used));
            l.end()
        };
        assert_eq!(line(LINE_MAX_LEN - 1).len(), LINE_MAX_LEN - 1);
        assert_eq!(line(LINE_MAX_LEN), "");
    }

    /// Measures sent until one arrives
    fn until_received(
        out: &mut JsonOutputs,
        listener: &std::net::TcpListener,
    ) -> std::net::TcpStream {
        let start = std::time::Instant::now();
        listener.set_nonblocking(true).unwrap();
        loop {
            out.radio(1, 2, 11, -3);
            if let Ok((peer, _)) = listener.accept() {
                peer.set_nonblocking(false).unwrap();
                return peer;
            }
            assert!(start.elapsed().as_secs() < 10, "no connection");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn stream_connected_again() {
        for local in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(listener) = std::net::TcpListener::bind(local) else {
                // no IPv6 on this machine
                continue;
            };
            let port = listener.local_addr().unwrap().port();
            let host = local.trim_end_matches(":0").trim_matches(['[', ']']);
            let addr = format!("{host}:{port}");
            let mut out = JsonOutputs::start(&Default::default(), Some(&addr), 0).unwrap();
            // the server of the stream restarts
            drop(until_received(&mut out, &listener));
            let mut peer = until_received(&mut out, &listener);
            out.event(3, 4, 1, "gpio0");
            out.stop();
            let mut got = String::new();
            std::io::Read::read_to_string(&mut peer, &mut got).unwrap();
            let last = got.lines().last();
            let event =
                "{\"stream\":\"event\",\"time\":\"3.000004\",\"value\":1,\"name\":\"gpio0\"}";
            assert_eq!(last, Some(event), "{addr}");
        }
    }

    /// Fluent Bit started after the program
    #[test]
    fn stream_server_started_later() {
        // a port of this process, below the ones of the outgoing connections
        let first = 30_100 + (std::process::id() % 80) as u16 * 10;
        let port = (first..first + 10)
            .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
            .unwrap();
        let addr = format!("127.0.0.1:{port}");
        let mut out = JsonOutputs::start(&Default::default(), Some(&addr), 0).unwrap();
        out.radio(1, 1, 11, -3);
        let listener = std::net::TcpListener::bind(&addr).unwrap();
        let mut peer = until_received(&mut out, &listener);
        out.stop();
        let mut got = String::new();
        std::io::Read::read_to_string(&mut peer, &mut got).unwrap();
        assert!(got.starts_with("{\"stream\":\"radio\",\"time\":\"1.000002\""));
    }

    /// The connection is waited for, without a new one for each line
    #[test]
    fn stream_server_slow_to_accept() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // room for one connection not accepted yet, taken
        // SAFETY: plain call on an open socket
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let addr = listener.local_addr().unwrap();
        let first = std::net::TcpStream::connect(addr).unwrap();
        let mut out = JsonOutputs::start(&Default::default(), Some(&addr.to_string()), 0).unwrap();
        let fd = |out: &JsonOutputs| {
            let socket = out.socket.as_ref().unwrap();
            socket.fd.as_ref().map(|fd| fd.as_raw_fd())
        };
        let connecting = fd(&out);
        assert!(connecting.is_some());
        for _ in 0..100 {
            out.radio(1, 1, 11, -3);
        }
        assert_eq!(fd(&out), connecting);
        drop(listener.accept().unwrap());
        drop(first);
        // the system tries again after a second
        let mut peer = until_received(&mut out, &listener);
        assert_eq!(fd(&out), connecting);
        out.stop();
        let mut got = String::new();
        std::io::Read::read_to_string(&mut peer, &mut got).unwrap();
        assert!(
            got.lines().all(|l| l.contains("\"time\":\"1.000002\"")),
            "{got}"
        );
    }

    #[test]
    fn slow_stream_never_waited() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut out = JsonOutputs::start(&Default::default(), Some(&addr), 0).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        // 12 MB, it reads nothing: more than the sockets hold
        let sent = 150_000;
        let start = std::time::Instant::now();
        for usec in 0..sent {
            out.radio(1, usec, 11, -3);
        }
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
        drop(out);
        // the lines dropped are whole ones, only the last one may be cut
        let mut got = String::new();
        std::io::Read::read_to_string(&mut peer, &mut got).unwrap();
        let lines: Vec<&str> = got.lines().collect();
        assert!((100..sent as usize).contains(&lines.len()));
        for line in &lines[..lines.len() - 1] {
            assert!(line.starts_with("{\"stream\":\"radio\""), "{line}");
            assert!(line.ends_with("\"rssi\":-3}"), "{line}");
        }
    }
}
