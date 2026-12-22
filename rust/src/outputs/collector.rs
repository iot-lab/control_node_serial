// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Measures sent to the measures-collector (plans/measures-collector/ of
//! iot-lab-workspace): consumption and radio measures gathered in blocks
//! sent every 100 ms, events and sniffer records as they come. A sender
//! thread owns the connection; the queue to it holds about a minute of
//! consumption blocks, past that records are dropped and a loss record
//! tells the collector.
//!
//! The gateway kills the process 5 s after SIGTERM: every network wait is
//! bounded (connect, write, answer to the end) and the stop gives up after
//! STOP_TIMEOUT.
//!
//! Records still in the socket buffers when a connection breaks are lost
//! without a loss record: only the records written since the connection
//! was last seen open are counted.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::SampledMeasure;
use super::collector_protocol::{self as protocol, ConsumptionBlock, Record, SampledBlock};
use crate::print_error;

const BLOCK_PERIOD: Duration = Duration::from_millis(100);
/// A block never holds more (u16 count of the protocol)
const BLOCK_MAX: usize = 8192;
/// A PPK2 measure further from the time its block gives it starts a new
/// block (samples lost, clock dated again)
const SAMPLED_SLACK_US: u64 = 2;
/// Records queued for the sender: about a minute at one consumption block
/// each 100 ms (radio blocks, events and sniffer records share it)
const QUEUE: usize = 600;
const RECONNECT_PERIOD: Duration = Duration::from_secs(1);
/// For all the addresses of the collector host
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A collector that no longer reads: the connection is given up
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// A collector that refuses the session closes the connection right after
/// the hello; it answers nothing before the end otherwise
const HELLO_WAIT: Duration = Duration::from_millis(200);
/// Wait for the collector to close the files at the end
const END_TIMEOUT: Duration = Duration::from_secs(2);
/// Whole stop of the output, below the 5 s after which the gateway kills
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// Encoded records written to the socket past this size
const OUT_FLUSH: usize = 64 * 1024;

enum Msg {
    Record(Record),
    Stop,
}

/// Measures of a record, the samples of a loss record
fn count(record: &Record) -> u64 {
    match record {
        Record::Consumption(b) => b.measures.len() as u64,
        Record::Sampled(b) => b.current.len() as u64,
        Record::Radio { measures, .. } => measures.len() as u64,
        Record::Loss(n) => *n,
        Record::Hello { .. } | Record::End => 0,
        Record::Event { .. } | Record::Sniffer { .. } => 1,
    }
}

enum ConnectError {
    Refused,
    Io(io::Error),
}

impl From<io::Error> for ConnectError {
    fn from(e: io::Error) -> Self {
        ConnectError::Io(e)
    }
}

/// Connection with the hello sent and not refused
fn connect(addr: &str, hello: &Record) -> Result<TcpStream, ConnectError> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut error = io::Error::new(ErrorKind::InvalidInput, "no address");
    let mut sock = None;
    for a in addr.to_socket_addrs()? {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&a, left) {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(e) => error = e,
        }
    }
    let mut sock = sock.ok_or(error)?;
    sock.set_nodelay(true)?;
    sock.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut out = Vec::new();
    protocol::encode(hello, &mut out);
    sock.write_all(&out)?;
    sock.set_read_timeout(Some(HELLO_WAIT))?;
    let mut b = [0u8; 1];
    match sock.peek(&mut b) {
        Ok(0) => Err(ConnectError::Refused),
        Ok(_) => Err(ConnectError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "unexpected answer to the hello",
        ))),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(sock),
        Err(e) if e.kind() == ErrorKind::ConnectionReset => Err(ConnectError::Refused),
        Err(e) => Err(e.into()),
    }
}

/// The peer closed or reset the connection (checked without waiting)
fn closed_by_peer(sock: &TcpStream) -> bool {
    let mut b = 0u8;
    // SAFETY: one byte buffer on the stack, descriptor owned by sock
    let n = unsafe {
        libc::recv(
            sock.as_raw_fd(),
            &mut b as *mut u8 as *mut libc::c_void,
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if n == 0 {
        return true;
    }
    if n < 0 {
        let e = io::Error::last_os_error();
        return !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted);
    }
    false
}

/// Owns the connection: records written in order, reconnection every
/// second while the collector is unreachable (records kept in the queue),
/// until the output stops: the records left are then lost
struct Sender {
    addr: String,
    hello: Record,
    stopping: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    conn: Option<TcpStream>,
    /// Records encoded, not written to the socket yet
    out: Vec<u8>,
    last_attempt: Option<Instant>,
    last_flush: Instant,
    /// One error message until the connection works again
    reported: bool,
    /// Measures and losses of the records written since the connection
    /// was last seen open: lost if it turns out closed
    unconfirmed: u64,
    /// Lost with a connection, reported on the next one
    lost: u64,
}

impl Sender {
    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let msg = match rx.try_recv() {
                Ok(m) => m,
                Err(TryRecvError::Disconnected) => Msg::Stop,
                Err(TryRecvError::Empty) => {
                    // nothing else waits: what is written goes out in one
                    // segment
                    if let Err(e) = self.flush()
                        && !self.failed(&e)
                    {
                        return;
                    }
                    rx.recv().unwrap_or(Msg::Stop)
                }
            };
            let record = match msg {
                Msg::Record(r) => r,
                Msg::Stop => Record::End,
            };
            let end = record == Record::End;
            if !self.connected(end) {
                return;
            }
            self.encode(&record);
            let due =
                end || self.out.len() >= OUT_FLUSH || self.last_flush.elapsed() >= BLOCK_PERIOD;
            if due && let Err(e) = self.flush() {
                if !self.failed(&e) {
                    return;
                }
                continue;
            }
            if end {
                self.wait_end();
                return;
            }
        }
    }

    fn encode(&mut self, record: &Record) {
        protocol::encode(record, &mut self.out);
        self.unconfirmed += count(record);
    }

    /// Connected, or false when the sender ends: session refused, or
    /// collector unreachable at the end
    fn connected(&mut self, end: bool) -> bool {
        while self.conn.is_none() {
            if let Some(t) = self.last_attempt {
                let elapsed = t.elapsed();
                if elapsed < RECONNECT_PERIOD {
                    thread::sleep(RECONNECT_PERIOD - elapsed);
                }
            }
            self.last_attempt = Some(Instant::now());
            match connect(&self.addr, &self.hello) {
                Ok(sock) => {
                    self.conn = Some(sock);
                    self.last_flush = Instant::now();
                    if self.lost > 0 {
                        let lost = std::mem::take(&mut self.lost);
                        self.encode(&Record::Loss(lost));
                    }
                }
                Err(ConnectError::Refused) => {
                    print_error(&format!(
                        "collector {}: session refused, measures not sent\n",
                        self.addr
                    ));
                    self.dead.store(true, Ordering::Relaxed);
                    return false;
                }
                Err(ConnectError::Io(e)) => {
                    if !self.reported {
                        print_error(&format!("collector {}: {e}\n", self.addr));
                        self.reported = true;
                    }
                }
            }
            if self.conn.is_none() && (end || self.stopping.load(Ordering::Relaxed)) {
                if !end {
                    print_error(&format!(
                        "collector {}: unreachable at the end, measures lost\n",
                        self.addr
                    ));
                }
                return false;
            }
        }
        true
    }

    /// Records written, then the connection checked open
    fn flush(&mut self) -> io::Result<()> {
        let Some(sock) = &mut self.conn else {
            return Ok(());
        };
        if !self.out.is_empty() {
            sock.write_all(&self.out)?;
            self.out.clear();
        }
        if closed_by_peer(sock) {
            return Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                "connection closed by the collector",
            ));
        }
        self.unconfirmed = 0;
        self.reported = false;
        self.last_flush = Instant::now();
        Ok(())
    }

    /// Connection given up; false when the sender ends (stopping)
    fn failed(&mut self, e: &io::Error) -> bool {
        if !self.reported {
            print_error(&format!("collector {}: {e}\n", self.addr));
            self.reported = true;
        }
        self.lost += self.unconfirmed;
        self.unconfirmed = 0;
        self.out.clear();
        self.conn = None;
        if self.stopping.load(Ordering::Relaxed) {
            print_error(&format!(
                "collector {}: not reached at the end, measures lost\n",
                self.addr
            ));
            return false;
        }
        true
    }

    /// Answer of the collector to the end record: files closed
    fn wait_end(&mut self) {
        let Some(mut sock) = self.conn.take() else {
            return;
        };
        let _ = sock.set_read_timeout(Some(END_TIMEOUT));
        let mut ack = [0u8; 1];
        if sock.read_exact(&mut ack).is_err() || ack[0] != protocol::END {
            print_error(&format!("collector {}: no answer to the end\n", self.addr));
        }
    }
}

pub struct CollectorOutput {
    addr: String,
    tx: SyncSender<Msg>,
    sender: Option<JoinHandle<()>>,
    /// Disconnected when the sender thread ends
    done: Receiver<()>,
    stopping: Arc<AtomicBool>,
    /// Session refused: measures no longer sent
    dead: Arc<AtomicBool>,
    block: Option<ConsumptionBlock>,
    block_start: Instant,
    sampled: Option<SampledBlock>,
    sampled_start: Instant,
    /// Radio block: base time and (dt us, channel, rssi)
    radio_sec: u32,
    radio_usec: u32,
    radio: Vec<(u32, u8, i8)>,
    radio_start: Instant,
    /// Measures dropped because the queue was full, not reported yet
    dropped: u64,
}

/// Offset of `time_us` in a block based at `base_us`, if it fits
fn block_dt(base_us: u64, time_us: u64) -> Option<u32> {
    time_us
        .checked_sub(base_us)
        .and_then(|dt| u32::try_from(dt).ok())
}

impl CollectorOutput {
    /// `token`: the token of the session the site manager opened at the
    /// collector for the experiment of the node
    pub fn start(addr: &str, node: &str, stream_period_ms: u32, token: &str) -> CollectorOutput {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let (done_tx, done) = mpsc::channel::<()>();
        let hello = Record::Hello {
            version: protocol::VERSION,
            stream_period_ms,
            node: node.to_string(),
            token: token.to_string(),
        };
        let stopping = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let s = Sender {
            addr: addr.to_string(),
            hello,
            stopping: stopping.clone(),
            dead: dead.clone(),
            conn: None,
            out: Vec::with_capacity(OUT_FLUSH),
            last_attempt: None,
            last_flush: Instant::now(),
            reported: false,
            unconfirmed: 0,
            lost: 0,
        };
        let sender = thread::spawn(move || {
            let _done = done_tx;
            s.run(rx);
        });
        CollectorOutput {
            addr: addr.to_string(),
            tx,
            sender: Some(sender),
            done,
            stopping,
            dead,
            block: None,
            block_start: Instant::now(),
            sampled: None,
            sampled_start: Instant::now(),
            radio_sec: 0,
            radio_usec: 0,
            radio: Vec::new(),
            radio_start: Instant::now(),
            dropped: 0,
        }
    }

    fn dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    fn queue(&mut self, record: Record) {
        if self.dead() {
            return;
        }
        let n = count(&record);
        if self.dropped > 0 {
            match self.tx.try_send(Msg::Record(Record::Loss(self.dropped))) {
                Ok(()) => self.dropped = 0,
                Err(_) => {
                    self.dropped += n;
                    return;
                }
            }
        }
        match self.tx.try_send(Msg::Record(record)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => self.dropped += n,
        }
    }

    fn send_block(&mut self) {
        if let Some(b) = self.block.take() {
            self.queue(Record::Consumption(b));
        }
    }

    fn send_sampled(&mut self) {
        if let Some(b) = self.sampled.take() {
            self.queue(Record::Sampled(b));
        }
    }

    fn send_radio(&mut self) {
        if !self.radio.is_empty() {
            let measures = std::mem::take(&mut self.radio);
            self.queue(Record::Radio {
                sec: self.radio_sec,
                usec: self.radio_usec,
                measures,
            });
        }
    }

    /// p, v, c NaN when not measured: the fields of the first measure of
    /// a block are the fields of the block
    pub fn consumption(&mut self, sec: u32, usec: u32, p: f64, v: f64, c: f64) {
        if self.dead() {
            return;
        }
        let fields = [p, v, c]
            .iter()
            .zip([protocol::POWER, protocol::VOLTAGE, protocol::CURRENT])
            .filter(|(x, _)| !x.is_nan())
            .fold(0, |m, (_, bit)| m | bit);
        let time_us = u64::from(sec) * 1_000_000 + u64::from(usec);
        let fits = self.block.as_ref().is_some_and(|b| {
            let base = u64::from(b.sec) * 1_000_000 + u64::from(b.usec);
            b.fields == fields && b.measures.len() < BLOCK_MAX && block_dt(base, time_us).is_some()
        });
        if !fits || self.block_start.elapsed() >= BLOCK_PERIOD {
            self.send_block();
        }
        let b = self.block.get_or_insert_with(|| ConsumptionBlock {
            sec,
            usec,
            fields,
            measures: Vec::with_capacity(1024),
        });
        if b.measures.is_empty() {
            self.block_start = Instant::now();
        }
        let base = u64::from(b.sec) * 1_000_000 + u64::from(b.usec);
        let mut values = Vec::with_capacity(protocol::field_count(fields));
        values.extend(
            [p, v, c]
                .into_iter()
                .filter(|x| !x.is_nan())
                .map(|x| x as f32),
        );
        b.measures.push(((time_us - base) as u32, values));
    }

    /// PPK2 measure: added to the block if it has the same fields and
    /// voltage and its time is the one the block gives it (within
    /// SAMPLED_SLACK_US: no sample lost, no new dating of the clock)
    pub fn sampled(&mut self, m: &SampledMeasure) {
        if self.dead() {
            return;
        }
        let time_us = u64::from(m.sec) * 1_000_000 + u64::from(m.usec);
        let fits = self.sampled.as_ref().is_some_and(|b| {
            let (sec, usec) = b.time(b.current.len());
            let expected = u64::from(sec) * 1_000_000 + u64::from(usec);
            b.fields == m.fields
                && b.voltage == m.voltage
                && b.current.len() < BLOCK_MAX
                && time_us.abs_diff(expected) <= SAMPLED_SLACK_US
        });
        if !fits || self.sampled_start.elapsed() >= BLOCK_PERIOD {
            self.send_sampled();
        }
        let b = self.sampled.get_or_insert_with(|| SampledBlock {
            sec: m.sec,
            usec: m.usec,
            period_ns: m.period_ns,
            fields: m.fields,
            voltage: m.voltage,
            current: Vec::with_capacity(1024),
            min: Vec::new(),
            max: Vec::new(),
        });
        if b.current.is_empty() {
            self.sampled_start = Instant::now();
        }
        b.current.push(m.current);
        if b.fields & protocol::MINMAX != 0 {
            b.min.push(m.min);
            b.max.push(m.max);
        }
    }

    pub fn radio(&mut self, sec: u32, usec: u32, channel: u32, rssi: i32) {
        if self.dead() {
            return;
        }
        let time_us = u64::from(sec) * 1_000_000 + u64::from(usec);
        if !self.radio.is_empty() {
            let base = u64::from(self.radio_sec) * 1_000_000 + u64::from(self.radio_usec);
            if self.radio.len() >= BLOCK_MAX
                || block_dt(base, time_us).is_none()
                || self.radio_start.elapsed() >= BLOCK_PERIOD
            {
                self.send_radio();
            }
        }
        if self.radio.is_empty() {
            self.radio_sec = sec;
            self.radio_usec = usec;
            self.radio_start = Instant::now();
        }
        let base = u64::from(self.radio_sec) * 1_000_000 + u64::from(self.radio_usec);
        self.radio
            .push(((time_us - base) as u32, channel as u8, rssi as i8));
    }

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
        self.queue(Record::Sniffer {
            sec,
            usec,
            channel: channel as u8,
            rssi: rssi as i8,
            lqi: lqi as u8,
            crc_ok,
            length: u8::try_from(length).unwrap_or(u8::MAX),
        });
    }

    pub fn event(&mut self, sec: u32, usec: u32, value: u32, name: &str) {
        self.queue(Record::Event {
            sec,
            usec,
            value,
            name: name.to_string(),
        });
    }

    /// Blocks older than the block period go out even without new measures
    pub fn tick(&mut self) {
        if self.block_start.elapsed() >= BLOCK_PERIOD {
            self.send_block();
        }
        if self.sampled_start.elapsed() >= BLOCK_PERIOD {
            self.send_sampled();
        }
        if self.radio_start.elapsed() >= BLOCK_PERIOD {
            self.send_radio();
        }
    }

    /// Queued unless the queue stays full until `deadline`
    fn send_until(&self, mut msg: Msg, deadline: Instant) -> bool {
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => return true,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(m)) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    msg = m;
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// Last blocks, end record, answer of the collector (files closed),
    /// given up after STOP_TIMEOUT
    pub fn stop(&mut self) {
        let deadline = Instant::now() + STOP_TIMEOUT;
        self.stopping.store(true, Ordering::Relaxed);
        self.send_block();
        self.send_sampled();
        self.send_radio();
        if self.dropped > 0
            && !self.dead()
            && self.send_until(Msg::Record(Record::Loss(self.dropped)), deadline)
        {
            self.dropped = 0;
        }
        self.send_until(Msg::Stop, deadline);
        let left = deadline.saturating_duration_since(Instant::now());
        match self.done.recv_timeout(left) {
            Err(RecvTimeoutError::Timeout) => {
                print_error(&format!(
                    "collector {}: no end after {} s, measures lost\n",
                    self.addr,
                    STOP_TIMEOUT.as_secs()
                ));
                // the sender thread is left, ended with the process
                self.sender = None;
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(h) = self.sender.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn blocks_events_and_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            let (mut s, _) = accept(&listener);
            let mut buf = Vec::new();
            let mut records = Vec::new();
            while let Some(r) = protocol::read_record(&mut s, &mut buf).unwrap() {
                let end = r == Record::End;
                records.push(r);
                if end {
                    s.write_all(&[protocol::END]).unwrap();
                    break;
                }
            }
            records
        });
        let mut out = CollectorOutput::start(&addr, "custom-2", 100, "0123456789abcdef");
        out.consumption(10, 999_000, f64::NAN, f64::NAN, 0.5);
        out.consumption(11, 500, f64::NAN, f64::NAN, 0.25);
        out.event(11, 600, 1, "gpio0");
        out.sniffer(11, 650, 26, -37, 255, true, 24);
        // other fields: a new block
        out.consumption(11, 700, 1.0, 3.0, 0.25);
        out.stop();
        let records = collector.join().unwrap();
        assert_eq!(
            records[0],
            Record::Hello {
                version: protocol::VERSION,
                stream_period_ms: 100,
                node: "custom-2".into(),
                token: "0123456789abcdef".into()
            }
        );
        assert_eq!(
            records[1],
            Record::Event {
                sec: 11,
                usec: 600,
                value: 1,
                name: "gpio0".into()
            }
        );
        assert_eq!(
            records[2],
            Record::Sniffer {
                sec: 11,
                usec: 650,
                channel: 26,
                rssi: -37,
                lqi: 255,
                crc_ok: true,
                length: 24
            }
        );
        assert_eq!(
            records[3],
            Record::Consumption(ConsumptionBlock {
                sec: 10,
                usec: 999_000,
                fields: protocol::CURRENT,
                measures: vec![(0, vec![0.5]), (1500, vec![0.25])],
            })
        );
        assert_eq!(
            records[4],
            Record::Consumption(ConsumptionBlock {
                sec: 11,
                usec: 700,
                fields: protocol::POWER | protocol::VOLTAGE | protocol::CURRENT,
                measures: vec![(0, vec![1.0, 3.0, 0.25])],
            })
        );
        assert_eq!(records[5], Record::End);
    }

    #[test]
    fn collector_unreachable() {
        // nothing listens: the output neither blocks nor fails
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let mut out = CollectorOutput::start(&addr, "n", 0, "");
        for i in 0..10 {
            out.consumption(1, i, f64::NAN, f64::NAN, 0.5);
        }
        let t = Instant::now();
        out.stop();
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    /// Test collectors fail instead of hanging when the output does not
    /// connect or send as expected
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    fn accept(listener: &TcpListener) -> (TcpStream, std::net::SocketAddr) {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            match listener.accept() {
                Ok((s, a)) => {
                    s.set_nonblocking(false).unwrap();
                    s.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
                    return (s, a);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no connection");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
    }

    /// Records of one connection, until the end (answered) or the end of
    /// the stream
    fn read_session(s: &mut TcpStream) -> Vec<Record> {
        let mut buf = Vec::new();
        let mut records = Vec::new();
        while let Ok(Some(r)) = protocol::read_record(s, &mut buf) {
            let end = r == Record::End;
            records.push(r);
            if end {
                s.write_all(&[protocol::END]).unwrap();
                break;
            }
        }
        records
    }

    #[test]
    fn collector_refusing_the_session() {
        // accepts the connections, reads the hello, closes: the output
        // stops sending, without retries
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = accepted.clone();
        thread::spawn(move || {
            for s in listener.incoming().flatten() {
                n.fetch_add(1, Ordering::Relaxed);
                let mut s = s;
                let mut buf = Vec::new();
                let _ = protocol::read_record(&mut s, &mut buf);
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "wrong");
        for i in 0..50 {
            out.consumption(1, i, f64::NAN, f64::NAN, 0.5);
            out.radio(1, i, 11, -50);
            out.tick();
            thread::sleep(Duration::from_millis(50));
        }
        assert!(out.dead());
        let t = Instant::now();
        out.stop();
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(accepted.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn stop_with_a_collector_that_never_reads() {
        // accepts, never reads nor answers: the stop still ends in time
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = thread::spawn(move || {
            let (s, _) = accept(&listener);
            thread::sleep(Duration::from_secs(8));
            drop(s);
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "");
        // more than the socket buffers hold
        for i in 0..(BLOCK_MAX as u32 * 400) {
            out.consumption(i / 1_000_000, i % 1_000_000, f64::NAN, f64::NAN, 0.5);
        }
        let t = Instant::now();
        out.stop();
        let elapsed = t.elapsed();
        assert!(
            elapsed < STOP_TIMEOUT + Duration::from_millis(500),
            "{elapsed:?}"
        );
        drop(peer);
    }

    #[test]
    fn radio_measures_in_blocks() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            let (mut s, _) = accept(&listener);
            read_session(&mut s)
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "");
        for i in 0..1000u32 {
            out.radio(5, i * 1000, 11 + i % 16, -(i as i32 % 90));
        }
        out.stop();
        let records = collector.join().unwrap();
        let radio: Vec<&Record> = records
            .iter()
            .filter(|r| matches!(r, Record::Radio { .. }))
            .collect();
        assert!(!radio.is_empty() && radio.len() <= 3, "{}", radio.len());
        let mut times = Vec::new();
        for r in radio {
            if let Record::Radio {
                sec,
                usec,
                measures,
            } = r
            {
                for (dt, channel, rssi) in measures {
                    let (s, u) = protocol::add_us(*sec, *usec, *dt);
                    times.push((s, u, *channel, *rssi));
                }
            }
        }
        assert_eq!(times.len(), 1000);
        assert_eq!(times[0], (5, 0, 11, 0));
        assert_eq!(times[999], (5, 999_000, 18, -9));
    }

    #[test]
    fn sampled_measures_in_blocks_cut_at_gaps() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            let (mut s, _) = accept(&listener);
            read_session(&mut s)
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "");
        let fields = protocol::CURRENT | protocol::MINMAX;
        // 100 us measures, a 200 us gap after the 500th
        for i in 0..1000u64 {
            let t = 5_000_000 + i * 100 + if i >= 500 { 200 } else { 0 };
            out.sampled(&SampledMeasure {
                sec: (t / 1_000_000) as u32,
                usec: (t % 1_000_000) as u32,
                period_ns: 100_000,
                fields,
                voltage: 3.0,
                current: i as f32,
                min: i as f32 - 0.5,
                max: i as f32 + 0.5,
            });
        }
        out.stop();
        let records = collector.join().unwrap();
        let blocks: Vec<&SampledBlock> = records
            .iter()
            .filter_map(|r| match r {
                Record::Sampled(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].current.len(), 500);
        assert_eq!(blocks[1].time(0), (5, 50_200));
        let mut n = 0;
        for b in blocks {
            for i in 0..b.current.len() {
                let t = 5_000_000 + n * 100 + if n >= 500 { 200 } else { 0 };
                assert_eq!(b.time(i), ((t / 1_000_000) as u32, (t % 1_000_000) as u32));
                assert_eq!((b.min[i], b.max[i]), (n as f32 - 0.5, n as f32 + 0.5));
                n += 1;
            }
        }
        assert_eq!(n, 1000);
    }

    #[test]
    fn loss_after_a_closed_connection() {
        // the first connection is closed by the collector after the
        // hello wait: the block written on it then is counted as lost on
        // the second one
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            let (mut s, _) = accept(&listener);
            let mut buf = Vec::new();
            let hello = protocol::read_record(&mut s, &mut buf).unwrap();
            assert!(matches!(hello, Some(Record::Hello { .. })));
            thread::sleep(Duration::from_millis(400));
            drop(s);
            let (mut s, _) = accept(&listener);
            read_session(&mut s)
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "");
        // connected at the first record
        out.event(0, 0, 1, "gpio0");
        thread::sleep(Duration::from_millis(800));
        for i in 0..3 {
            out.consumption(1, i, f64::NAN, f64::NAN, 0.5);
        }
        thread::sleep(Duration::from_millis(150));
        out.tick();
        thread::sleep(Duration::from_millis(100));
        out.consumption(2, 0, f64::NAN, f64::NAN, 0.25);
        out.stop();
        let records = collector.join().unwrap();
        assert!(matches!(records[0], Record::Hello { .. }));
        assert_eq!(records[1], Record::Loss(3));
        assert_eq!(
            records[2],
            Record::Consumption(ConsumptionBlock {
                sec: 2,
                usec: 0,
                fields: protocol::CURRENT,
                measures: vec![(0, vec![0.25])],
            })
        );
        assert_eq!(records[3], Record::End);
    }
}
