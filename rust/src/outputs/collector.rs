// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Measures sent to the measures-collector (plans/measures-collector/ of
//! iot-lab-workspace): consumption and radio measures gathered in blocks,
//! the blocks, events and sniffer records in batches sent every 100 ms: the
//! queue to the sender thread, which owns the connection, holds about a
//! minute whatever the number of records. Past that records are dropped and
//! a loss record tells the collector, by stream.
//!
//! The collector reports the records it wrote to the files: the others are
//! kept, and sent again on the next connection when one breaks. The
//! gateway tries again until the collector refuses the session.
//!
//! The gateway kills the process 5 s after SIGTERM: the stop gives up
//! after STOP_TIMEOUT.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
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
/// Records of a batch
const BATCH_MAX: usize = 1024;
/// Batches queued for the sender: about a minute at one each 100 ms
const QUEUE: usize = 600;
/// Bytes sent, or read from the queue, that the collector did not report
/// as written: past it the queue is no longer read
const PENDING_MAX: usize = 8 * 1024 * 1024;
const RECONNECT_PERIOD: Duration = Duration::from_secs(1);
/// For all the addresses of the collector host
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// A collector that no longer reads: the connection is given up
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Answer to the hello: the collector waits up to 10 s for the previous
/// connection to close its files
const WELCOME_TIMEOUT: Duration = Duration::from_secs(12);
/// Wait for a record or an answer
const POLL: Duration = Duration::from_millis(50);
/// Whole stop of the output, below the 5 s after which the gateway kills
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// Time to reach the collector again at the stop
const END_RECONNECT: Duration = Duration::from_millis(2500);
/// Data sent that nothing acknowledges (TCP): the collector host is gone
const DEAD_PEER_MS: libc::c_uint = 15_000;
/// Records written to the socket at once
const WRITE_MAX: usize = 64 * 1024;

enum Msg {
    Records(Vec<Record>),
    Stop,
}

/// Stream and number of the measures of a record
fn measures(record: &Record) -> (u8, u64) {
    match record {
        Record::Consumption(b) => (protocol::CONSUMPTION_STREAM, b.measures.len() as u64),
        Record::Sampled(b) => (protocol::CONSUMPTION_STREAM, b.current.len() as u64),
        Record::Radio { measures, .. } => (protocol::RADIO_STREAM, measures.len() as u64),
        Record::Event { .. } => (protocol::EVENT_STREAM, 1),
        Record::Sniffer { .. } => (protocol::SNIFFER_STREAM, 1),
        Record::Loss { stream, measures } => (*stream, *measures),
        _ => (protocol::CONSUMPTION_STREAM, 0),
    }
}

enum ConnectError {
    /// The session will never be accepted
    Refused(String),
    Io(io::Error),
}

impl From<io::Error> for ConnectError {
    fn from(e: io::Error) -> Self {
        ConnectError::Io(e)
    }
}

/// `TcpStream::connect_timeout` from an address of this host
fn connect_from(source: Ipv4Addr, to: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let SocketAddr::V4(to) = to else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "no IPv4 address of the collector",
        ));
    };
    // SAFETY: no pointer given, the new descriptor is owned by the stream
    let sock = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        TcpStream::from_raw_fd(fd)
    };
    // SO_SNDTIMEO, the time given to connect() too
    sock.set_write_timeout(Some(timeout))?;
    type Call =
        unsafe extern "C" fn(libc::c_int, *const libc::sockaddr, libc::socklen_t) -> libc::c_int;
    let calls: [(Call, SocketAddrV4); 2] = [
        (libc::bind, SocketAddrV4::new(source, 0)),
        (libc::connect, to),
    ];
    for (call, address) in calls {
        let address = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: address.port().to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(address.ip().octets()),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: open socket, IPv4 address of the size given
        let r = unsafe {
            call(
                sock.as_raw_fd(),
                (&raw const address).cast(),
                size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(sock)
}

/// Connection welcomed by the collector, with its count of the records
/// written
fn connect(
    addr: &str,
    source: Option<Ipv4Addr>,
    hello: &Record,
) -> Result<(TcpStream, u64), ConnectError> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut error = io::Error::new(ErrorKind::InvalidInput, "no address");
    let mut sock = None;
    for a in addr.to_socket_addrs()? {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let connected = match source {
            Some(source) => connect_from(source, a, left),
            None => TcpStream::connect_timeout(&a, left),
        };
        match connected {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(e) => error = e,
        }
    }
    let mut sock = sock.ok_or(error)?;
    sock.set_nodelay(true)?;
    let dead_peer = DEAD_PEER_MS;
    // SAFETY: open socket, the option value is a c_uint of the size given
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_USER_TIMEOUT,
            (&raw const dead_peer).cast(),
            size_of::<libc::c_uint>() as libc::socklen_t,
        );
    }
    sock.set_write_timeout(Some(WRITE_TIMEOUT))?;
    sock.set_read_timeout(Some(WELCOME_TIMEOUT))?;
    protocol::write_record(&mut sock, hello)?;
    match protocol::read_record(&mut sock, &mut Vec::new())? {
        Some(Record::Welcome(n)) => Ok((sock, n)),
        Some(Record::Refused(reason)) => Err(ConnectError::Refused(reason)),
        Some(_) => Err(ConnectError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "unexpected answer to the hello",
        ))),
        None => Err(ConnectError::Io(closed())),
    }
}

fn closed() -> io::Error {
    io::Error::new(
        ErrorKind::ConnectionAborted,
        "connection closed by the collector",
    )
}

/// Data to read, or the end of the connection, before the timeout
fn readable(sock: &TcpStream, timeout: Duration) -> bool {
    let mut p = libc::pollfd {
        fd: sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd on the stack, open socket
    unsafe { libc::poll(&mut p, 1, timeout.as_millis() as libc::c_int) > 0 }
}

/// A record not reported as written yet
struct Pending {
    bytes: Vec<u8>,
    stream: u8,
    measures: u64,
}

/// Owns the connection: the records in order, kept until the collector
/// wrote them, reconnection every second while it can't be reached
struct Sender {
    addr: String,
    source: Option<Ipv4Addr>,
    hello: Record,
    stopping: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    conn: Option<TcpStream>,
    last_attempt: Option<Instant>,
    /// One error message until the connection works again
    reported: bool,
    pending: VecDeque<Pending>,
    pending_bytes: usize,
    /// First of `pending` not sent on this connection
    unsent: usize,
    /// Records reported written, the ones before `pending`
    written: u64,
    /// The collector counts from here: 0, or the records written before it
    /// lost its count (restarted)
    base: u64,
    /// Bytes of the answers, up to a whole record
    answers: Vec<u8>,
    /// The end record was answered
    ended: bool,
}

impl Sender {
    fn run(mut self, rx: Receiver<Msg>) {
        let mut end = None;
        loop {
            if end.is_none() && self.pending_bytes < PENDING_MAX {
                match rx.recv_timeout(POLL) {
                    Ok(Msg::Records(records)) => {
                        for r in &records {
                            self.push(r);
                        }
                    }
                    Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => {
                        self.push(&Record::End);
                        end = Some(Instant::now());
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
            } else if let Some(sock) = &self.conn {
                readable(sock, POLL);
            } else {
                thread::sleep(POLL);
            }
            if self.conn.is_none() && !self.reconnect() {
                return;
            }
            // the answers first: a collector that stops says how many records
            // it wrote, then a record sent ends the connection
            if self.conn.is_some()
                && let Err(e) = self.read_answers().and_then(|()| self.send())
            {
                self.report(&e.to_string());
                self.conn = None;
            }
            if self.ended {
                return;
            }
            // a collector that restarts may be back in time
            if self.conn.is_none() && end.is_some_and(|t| t.elapsed() >= END_RECONNECT) {
                self.reported = false;
                self.report("unreachable at the end");
                return;
            }
        }
    }

    fn push(&mut self, record: &Record) {
        let mut bytes = Vec::new();
        protocol::encode(record, &mut bytes);
        let (stream, measures) = measures(record);
        self.pending_bytes += bytes.len();
        self.pending.push_back(Pending {
            bytes,
            stream,
            measures,
        });
    }

    fn report(&mut self, message: &str) {
        if !self.reported {
            print_error(&format!("collector {}: {message}\n", self.addr));
            self.reported = true;
        }
    }

    /// A connection tried each RECONNECT_PERIOD; false when the session is
    /// refused: the sender ends
    fn reconnect(&mut self) -> bool {
        if self
            .last_attempt
            .is_some_and(|t| t.elapsed() < RECONNECT_PERIOD)
        {
            return true;
        }
        self.last_attempt = Some(Instant::now());
        match connect(&self.addr, self.source, &self.hello) {
            Ok((sock, count)) => {
                if self.base + count < self.written {
                    // restarted, it counts from 0 again
                    self.base = self.written - count;
                }
                self.acknowledge(count);
                self.unsent = 0;
                self.answers.clear();
                self.conn = Some(sock);
                true
            }
            Err(ConnectError::Refused(reason)) => {
                self.dead.store(true, Ordering::Relaxed);
                // only the answer to the end was missed
                if self.pending.len() != 1 || !self.stopping.load(Ordering::Relaxed) {
                    print_error(&format!(
                        "collector {}: session refused ({reason}), measures not sent\n",
                        self.addr
                    ));
                }
                false
            }
            Err(ConnectError::Io(e)) => {
                self.report(&e.to_string());
                true
            }
        }
    }

    /// The records not sent on this connection yet
    fn send(&mut self) -> io::Result<()> {
        let Some(sock) = &mut self.conn else {
            return Ok(());
        };
        while self.unsent < self.pending.len() {
            let mut out = Vec::with_capacity(WRITE_MAX);
            let mut n = 0;
            for p in self.pending.iter().skip(self.unsent) {
                out.extend_from_slice(&p.bytes);
                n += 1;
                if out.len() >= WRITE_MAX {
                    break;
                }
            }
            sock.write_all(&out)?;
            self.unsent += n;
        }
        Ok(())
    }

    /// The answers received, without waiting
    fn read_answers(&mut self) -> io::Result<()> {
        loop {
            let Some(sock) = &mut self.conn else {
                return Ok(());
            };
            if !readable(sock, Duration::ZERO) {
                return Ok(());
            }
            let mut buf = [0u8; 256];
            let n = sock.read(&mut buf)?;
            if n == 0 {
                return Err(closed());
            }
            self.answers.extend_from_slice(&buf[..n]);
            while let Some(head) = self.answers.first_chunk::<5>() {
                let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
                if len > 256 {
                    return Err(io::Error::new(ErrorKind::InvalidData, "answer too long"));
                }
                if self.answers.len() < 5 + len {
                    break;
                }
                let answer = protocol::decode(head[0], &self.answers[5..5 + len])?;
                self.answers.drain(..5 + len);
                match answer {
                    Record::Written(n) => {
                        self.acknowledge(n);
                        self.reported = false;
                    }
                    Record::End => {
                        self.pending.clear();
                        self.ended = true;
                        return Ok(());
                    }
                    _ => {
                        return Err(io::Error::new(ErrorKind::InvalidData, "unexpected answer"));
                    }
                }
            }
        }
    }

    /// The collector wrote `count` records, by its count
    fn acknowledge(&mut self, count: u64) {
        while self.written < self.base + count {
            let Some(p) = self.pending.pop_front() else {
                return;
            };
            self.pending_bytes -= p.bytes.len();
            self.unsent = self.unsent.saturating_sub(1);
            self.written += 1;
        }
    }
}

impl Drop for Sender {
    /// Measures left, never reported as written
    fn drop(&mut self) {
        let mut lost = [0u64; 4];
        for p in &self.pending {
            lost[usize::from(p.stream)] += p.measures;
        }
        for (name, n) in ["consumption", "radio", "event", "sniffer"]
            .iter()
            .zip(lost)
        {
            if n > 0 {
                print_error(&format!(
                    "collector {}: {n} {name} measures not confirmed at the end\n",
                    self.addr
                ));
            }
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
    /// Closed blocks, events and sniffer records
    batch: Vec<Record>,
    batch_start: Instant,
    /// Measures dropped because the queue was full, not reported yet, by
    /// stream
    dropped: [u64; 4],
}

/// Offset of `time_us` in a block based at `base_us`, if it fits
fn block_dt(base_us: u64, time_us: u64) -> Option<u32> {
    time_us
        .checked_sub(base_us)
        .and_then(|dt| u32::try_from(dt).ok())
}

impl CollectorOutput {
    /// `token`: the token of the session the site manager opened at the
    /// collector for the experiment of the node; `source`: address the
    /// connections come from, that the collector checks, any without it
    pub fn start(
        addr: &str,
        node: &str,
        stream_period_ms: u32,
        token: &str,
        source: Option<Ipv4Addr>,
    ) -> CollectorOutput {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let (done_tx, done) = mpsc::channel::<()>();
        let hello = Record::Hello {
            version: protocol::VERSION,
            // random, from the keys of the hash maps
            run: std::hash::RandomState::new().build_hasher().finish(),
            stream_period_ms,
            node: node.to_string(),
            token: token.to_string(),
        };
        let stopping = Arc::new(AtomicBool::new(false));
        let dead = Arc::new(AtomicBool::new(false));
        let s = Sender {
            addr: addr.to_string(),
            source,
            hello,
            stopping: stopping.clone(),
            dead: dead.clone(),
            conn: None,
            last_attempt: None,
            reported: false,
            pending: VecDeque::new(),
            pending_bytes: 0,
            unsent: 0,
            written: 0,
            base: 0,
            answers: Vec::new(),
            ended: false,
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
            batch: Vec::new(),
            batch_start: Instant::now(),
            dropped: [0; 4],
        }
    }

    fn dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    /// The loss records of what was dropped
    fn losses(&self) -> Vec<Record> {
        (0u8..)
            .zip(self.dropped)
            .filter(|(_, n)| *n > 0)
            .map(|(stream, measures)| Record::Loss { stream, measures })
            .collect()
    }

    /// Records queued together, after the losses not reported yet, or
    /// dropped when the queue is full
    fn queue(&mut self, records: Vec<Record>) {
        if self.dead() || records.is_empty() {
            return;
        }
        let mut all = self.losses();
        let losses = all.len();
        all.extend(records);
        match self.tx.try_send(Msg::Records(all)) {
            Ok(()) => self.dropped = [0; 4],
            Err(TrySendError::Full(m) | TrySendError::Disconnected(m)) => {
                if let Msg::Records(all) = m {
                    for (stream, n) in all.iter().skip(losses).map(measures) {
                        self.dropped[usize::from(stream)] += n;
                    }
                }
            }
        }
    }

    fn send_batch(&mut self) {
        let batch = std::mem::take(&mut self.batch);
        self.queue(batch);
    }

    fn add_to_batch(&mut self, record: Record) {
        if self.dead() {
            return;
        }
        if self.batch.is_empty() {
            self.batch_start = Instant::now();
        }
        self.batch.push(record);
        if self.batch.len() >= BATCH_MAX || self.batch_start.elapsed() >= BLOCK_PERIOD {
            self.send_batch();
        }
    }

    // The closed blocks go in the batch: short ones, cut at gaps or by a
    // wall clock corrected all the time, take no more places in the queue

    fn close_block(&mut self) {
        if let Some(b) = self.block.take() {
            self.add_to_batch(Record::Consumption(b));
        }
    }

    fn close_sampled(&mut self) {
        if let Some(b) = self.sampled.take() {
            self.add_to_batch(Record::Sampled(b));
        }
    }

    fn close_radio(&mut self) {
        if !self.radio.is_empty() {
            let measures = std::mem::take(&mut self.radio);
            self.add_to_batch(Record::Radio {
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
        let due = self.block.is_some() && self.block_start.elapsed() >= BLOCK_PERIOD;
        if !fits || due {
            self.close_block();
        }
        if due {
            self.send_batch();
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
        let due = self.sampled.is_some() && self.sampled_start.elapsed() >= BLOCK_PERIOD;
        if !fits || due {
            self.close_sampled();
        }
        if due {
            self.send_batch();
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
            let due = self.radio_start.elapsed() >= BLOCK_PERIOD;
            if self.radio.len() >= BLOCK_MAX || block_dt(base, time_us).is_none() || due {
                self.close_radio();
            }
            if due {
                self.send_batch();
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
        self.add_to_batch(Record::Sniffer {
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
        self.add_to_batch(Record::Event {
            sec,
            usec,
            value,
            name: name.to_string(),
        });
    }

    /// Blocks older than the block period go out even without new measures
    pub fn tick(&mut self) {
        let mut due = self.batch_start.elapsed() >= BLOCK_PERIOD;
        if self.block.is_some() && self.block_start.elapsed() >= BLOCK_PERIOD {
            self.close_block();
            due = true;
        }
        if self.sampled.is_some() && self.sampled_start.elapsed() >= BLOCK_PERIOD {
            self.close_sampled();
            due = true;
        }
        if !self.radio.is_empty() && self.radio_start.elapsed() >= BLOCK_PERIOD {
            self.close_radio();
            due = true;
        }
        if due {
            self.send_batch();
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
        self.close_block();
        self.close_sampled();
        self.close_radio();
        self.send_batch();
        let losses = self.losses();
        if !losses.is_empty() && !self.dead() && self.send_until(Msg::Records(losses), deadline) {
            self.dropped = [0; 4];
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
            read_session(&mut s)
        });
        let mut out = CollectorOutput::start(&addr, "custom-2", 100, "0123456789abcdef", None);
        out.consumption(10, 999_000, f64::NAN, f64::NAN, 0.5);
        out.consumption(11, 500, f64::NAN, f64::NAN, 0.25);
        out.event(11, 600, 1, "gpio0");
        out.sniffer(11, 650, 26, -37, 255, true, 24);
        // other fields: a new block
        out.consumption(11, 700, 1.0, 3.0, 0.25);
        out.stop();
        let records = collector.join().unwrap();
        let Record::Hello {
            version,
            node,
            token,
            ..
        } = &records[0]
        else {
            panic!("{:?}", records[0]);
        };
        assert_eq!(*version, protocol::VERSION);
        assert_eq!(
            (node.as_str(), token.as_str()),
            ("custom-2", "0123456789abcdef")
        );
        // the blocks join the batch of the events when they are closed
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
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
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
            let answer = match r {
                Record::Hello { .. } => Some(Record::Welcome(0)),
                Record::End => Some(Record::End),
                _ => None,
            };
            records.push(r);
            if let Some(a) = answer {
                protocol::write_record(s, &a).unwrap();
                if a == Record::End {
                    break;
                }
            }
        }
        records
    }

    #[test]
    fn collector_refusing_the_session() {
        // the first connection closed without an answer: tried again; the
        // second one refused: the output stops sending
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = accepted.clone();
        thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let first = n.fetch_add(1, Ordering::Relaxed) == 0;
                let mut s = s;
                let mut buf = Vec::new();
                let _ = protocol::read_record(&mut s, &mut buf);
                if !first {
                    protocol::write_record(&mut s, &Record::Refused("ended".into())).unwrap();
                }
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "wrong", None);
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
        assert_eq!(accepted.load(Ordering::Relaxed), 2);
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
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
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
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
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
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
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

    fn current(sec: u32) -> Record {
        Record::Consumption(ConsumptionBlock {
            sec,
            usec: 0,
            fields: protocol::CURRENT,
            measures: vec![(0, vec![0.5])],
        })
    }

    /// Reads the hello, answers with the records written, reads `n` records
    fn welcome(s: &mut TcpStream, written: u64, n: usize) -> Vec<Record> {
        let mut buf = Vec::new();
        let hello = protocol::read_record(s, &mut buf).unwrap();
        assert!(matches!(hello, Some(Record::Hello { .. })));
        protocol::write_record(s, &Record::Welcome(written)).unwrap();
        (0..n)
            .map(|_| protocol::read_record(s, &mut buf).unwrap().unwrap())
            .collect()
    }

    #[test]
    fn records_not_written_sent_again() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            // three records, one written: the connection breaks
            let (mut s, _) = accept(&listener);
            let first = welcome(&mut s, 0, 3);
            protocol::write_record(&mut s, &Record::Written(1)).unwrap();
            thread::sleep(Duration::from_millis(200));
            drop(s);
            // a second one was written meanwhile, says the welcome
            let (mut s, _) = accept(&listener);
            let second = welcome(&mut s, 2, 1);
            protocol::write_record(&mut s, &Record::Written(3)).unwrap();
            thread::sleep(Duration::from_millis(200));
            drop(s);
            // the collector restarted: it counts from 0 again
            let (mut s, _) = accept(&listener);
            let third = welcome(&mut s, 0, 1);
            protocol::write_record(&mut s, &Record::Written(1)).unwrap();
            thread::sleep(Duration::from_millis(200));
            drop(s);
            let (mut s, _) = accept(&listener);
            let fourth = welcome(&mut s, 1, 1);
            protocol::write_record(&mut s, &Record::End).unwrap();
            (first, second, third, fourth)
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        for sec in 1..=3 {
            out.consumption(sec, 0, f64::NAN, f64::NAN, 0.5);
            out.close_block();
            out.send_batch();
        }
        thread::sleep(Duration::from_millis(1800));
        out.consumption(4, 0, f64::NAN, f64::NAN, 0.5);
        out.close_block();
        out.send_batch();
        thread::sleep(Duration::from_millis(2500));
        out.stop();
        let (first, second, third, fourth) = collector.join().unwrap();
        assert_eq!(first, [current(1), current(2), current(3)]);
        assert_eq!(second, [current(3)]);
        assert_eq!(third, [current(4)]);
        assert_eq!(fourth, [Record::End]);
    }

    #[test]
    fn last_count_of_a_collector_that_stops() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            let (mut s, _) = accept(&listener);
            let first = welcome(&mut s, 0, 3);
            // records go on coming, that it does not read: the connection
            // is reset right after the count
            thread::sleep(Duration::from_millis(100));
            protocol::write_record(&mut s, &Record::Written(3)).unwrap();
            drop(s);
            // the next collector counts from 0 again
            let (mut s, _) = accept(&listener);
            (first, welcome(&mut s, 0, 1))
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        let mut sec = 0;
        while !collector.is_finished() {
            sec += 1;
            out.consumption(sec, 0, f64::NAN, f64::NAN, 0.5);
            out.close_block();
            out.send_batch();
            thread::sleep(Duration::from_millis(5));
        }
        let (first, next) = collector.join().unwrap();
        assert_eq!(first, [current(1), current(2), current(3)]);
        assert_eq!(next, [current(4)], "sent twice");
    }

    #[test]
    fn connection_from_the_address_of_the_node() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let source = Ipv4Addr::new(127, 0, 0, 2);
        let mut out = CollectorOutput::start(&addr, "n", 0, "", Some(source));
        let (mut s, peer) = accept(&listener);
        assert_eq!(peer.ip(), source);
        out.event(1, 0, 1, "gpio0");
        let collector = thread::spawn(move || read_session(&mut s).len());
        out.stop();
        assert_eq!(collector.join().unwrap(), 3);
        // not an address of this host, nobody there
        let not_ours = Ipv4Addr::new(192, 0, 2, 1);
        let to = listener.local_addr().unwrap();
        let timeout = Duration::from_secs(1);
        assert!(connect_from(not_ours, to, timeout).is_err());
        drop(listener);
        let e = connect_from(source, to, timeout).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ConnectionRefused);
        assert!(connect_from(source, "[::1]:1".parse().unwrap(), timeout).is_err());
    }

    #[test]
    fn losses_by_stream_and_events_in_batches() {
        // nothing listens: the queue fills up
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        for i in 0..5000 {
            out.event(1, i, 1, "gpio0");
        }
        // some batches, not one place of the queue an event
        assert_eq!(out.dropped, [0; 4]);
        // nor a block, when each measure starts one: more of them than places
        for i in 0..5000u32 {
            out.sampled(&SampledMeasure {
                sec: 1,
                usec: i * 150,
                period_ns: 100_000,
                fields: protocol::CURRENT,
                voltage: 3.0,
                current: 0.5,
                min: 0.5,
                max: 0.5,
            });
        }
        assert_eq!(out.dropped, [0; 4]);
        out.dropped = [7, 0, 2, 0];
        assert_eq!(
            out.losses(),
            [
                Record::Loss {
                    stream: protocol::CONSUMPTION_STREAM,
                    measures: 7
                },
                Record::Loss {
                    stream: protocol::EVENT_STREAM,
                    measures: 2
                }
            ]
        );
        out.stop();
    }

    #[test]
    fn what_a_full_queue_drops_is_told() {
        let mut out = CollectorOutput::start("127.0.0.1:9", "n", 0, "", None);
        // a queue of one place, that nothing reads for now
        let (tx, queue) = mpsc::sync_channel(1);
        out.tx = tx;
        let event = |usec| Record::Event {
            sec: 1,
            usec,
            value: 1,
            name: "gpio0".into(),
        };
        out.queue(vec![event(1)]);
        assert_eq!(out.dropped, [0; 4]);
        out.queue(vec![event(2), current(1), event(3)]);
        out.queue(vec![event(4)]);
        assert_eq!(out.dropped, [1, 0, 3, 0]);
        let received = || match queue.recv_timeout(TEST_TIMEOUT) {
            Ok(Msg::Records(records)) => records,
            _ => panic!("no records"),
        };
        assert_eq!(received(), [event(1)]);
        out.queue(vec![event(5)]);
        let loss = |stream, measures| Record::Loss { stream, measures };
        assert_eq!(
            received(),
            [
                loss(protocol::CONSUMPTION_STREAM, 1),
                loss(protocol::EVENT_STREAM, 3),
                event(5)
            ]
        );
        assert_eq!(out.dropped, [0; 4]);
    }

    #[test]
    fn wrong_answers_of_the_collector() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            // not the answer to a hello
            let (mut s, _) = accept(&listener);
            let _ = protocol::read_record(&mut s, &mut Vec::new());
            protocol::write_record(&mut s, &Record::Written(1)).unwrap();
            // welcomed, then a record longer than any answer
            let (mut s, _) = accept(&listener);
            let first = welcome(&mut s, 0, 1);
            s.write_all(&[protocol::WRITTEN, 0, 4, 0, 0]).unwrap();
            // the end answered in two pieces
            let (mut s, _) = accept(&listener);
            let second = welcome(&mut s, 0, 2);
            let mut end = Vec::new();
            protocol::encode(&Record::End, &mut end);
            s.write_all(&end[..2]).unwrap();
            thread::sleep(Duration::from_millis(100));
            s.write_all(&end[2..]).unwrap();
            (first, second)
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        out.consumption(1, 0, f64::NAN, f64::NAN, 0.5);
        out.close_block();
        out.send_batch();
        // tried again each second
        thread::sleep(Duration::from_millis(1500));
        let t = Instant::now();
        out.stop();
        assert!(t.elapsed() < STOP_TIMEOUT, "{:?}", t.elapsed());
        let (first, second) = collector.join().unwrap();
        assert_eq!(first, [current(1)]);
        assert_eq!(second, [current(1), Record::End]);
    }

    fn sampled(usec: u32) -> SampledMeasure {
        SampledMeasure {
            sec: 1,
            usec,
            period_ns: 10_000_000,
            fields: protocol::CURRENT,
            voltage: 3.0,
            current: 0.5,
            min: 0.5,
            max: 0.5,
        }
    }

    /// The measures of a PPK2 seen while they are made, the last ones too when
    /// they stop
    #[test]
    fn sampled_measures_sent_each_100_ms() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, received) = mpsc::channel();
        thread::spawn(move || {
            let (mut s, _) = accept(&listener);
            welcome(&mut s, 0, 0);
            let mut buf = Vec::new();
            while let Ok(Some(r)) = protocol::read_record(&mut s, &mut buf) {
                let _ = tx.send(r);
            }
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        for i in 0..30 {
            out.sampled(&sampled(i * 10_000));
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(BLOCK_PERIOD);
        out.tick();
        let (mut blocks, mut measures) = (0, 0);
        while measures < 30 {
            let Ok(Record::Sampled(b)) = received.recv_timeout(TEST_TIMEOUT) else {
                panic!("{measures} measures received");
            };
            assert_eq!(b.time(0), (1, measures * 10_000));
            measures += b.current.len() as u32;
            blocks += 1;
        }
        assert!((2..15).contains(&blocks), "{blocks} blocks");
    }

    /// All the ones made while the collector restarted, in their order
    #[test]
    fn records_waiting_for_the_collector() {
        const EVENTS: u32 = 10_000;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            // tried again after a second
            drop(accept(&listener));
            let (mut s, _) = accept(&listener);
            let events = welcome(&mut s, 0, EVENTS as usize);
            assert_eq!(read_session(&mut s), [Record::End]);
            events
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        // some 300 kB: written in pieces
        for usec in 0..EVENTS {
            out.event(1, usec, 1, "gpio0");
        }
        out.stop();
        let events = collector.join().unwrap();
        for (i, event) in (0..).zip(events) {
            assert!(
                matches!(event, Record::Event { usec, .. } if usec == i),
                "{event:?}, not {i}"
            );
        }
    }

    #[test]
    fn answers_cut_too_large_and_out_of_place() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let collector = thread::spawn(move || {
            // the count in two pieces, then an answer that has no place there
            let (mut s, _) = accept(&listener);
            let first = welcome(&mut s, 0, 1);
            let mut written = Vec::new();
            protocol::encode(&Record::Written(1), &mut written);
            s.write_all(&written[..7]).unwrap();
            thread::sleep(Duration::from_millis(100));
            s.write_all(&written[7..]).unwrap();
            protocol::write_record(&mut s, &Record::Welcome(0)).unwrap();
            // more records written than sent
            let (mut s, _) = accept(&listener);
            let second = welcome(&mut s, 1, 1);
            protocol::write_record(&mut s, &Record::Written(9)).unwrap();
            (first, second, read_session(&mut s))
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "", None);
        let mut send = |sec| {
            out.consumption(sec, 0, f64::NAN, f64::NAN, 0.5);
            out.close_block();
            out.send_batch();
        };
        send(1);
        thread::sleep(Duration::from_millis(500));
        send(2);
        thread::sleep(Duration::from_millis(1000));
        out.stop();
        let (first, second, end) = collector.join().unwrap();
        assert_eq!(first, [current(1)]);
        assert_eq!(second, [current(2)], "the first one was written");
        assert_eq!(end, [Record::End]);
    }

    /// The end waits for room in the queue: a collector that comes back late
    #[test]
    fn stop_with_a_full_queue() {
        let mut out = CollectorOutput::start("127.0.0.1:9", "n", 0, "", None);
        let (tx, queue) = mpsc::sync_channel(1);
        out.tx = tx;
        let event = Record::Event {
            sec: 1,
            usec: 0,
            value: 1,
            name: "gpio0".into(),
        };
        out.queue(vec![event.clone()]);
        out.queue(vec![current(1)]);
        assert_eq!(out.dropped, [1, 0, 0, 0]);
        let reader = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            let mut records = Vec::new();
            loop {
                match queue.recv_timeout(TEST_TIMEOUT).unwrap() {
                    Msg::Records(r) => records.extend(r),
                    Msg::Stop => return records,
                }
            }
        });
        out.stop();
        let loss = Record::Loss {
            stream: protocol::CONSUMPTION_STREAM,
            measures: 1,
        };
        assert_eq!(reader.join().unwrap(), [event, loss]);
        assert_eq!(out.dropped, [0; 4]);
    }

    /// Nothing gathered for a collector that will never take it
    #[test]
    fn no_measure_kept_once_refused() {
        let mut out = CollectorOutput::start("127.0.0.1:9", "n", 0, "", None);
        out.dead.store(true, Ordering::Relaxed);
        out.sampled(&sampled(0));
        out.consumption(1, 0, 1.0, 1.0, 1.0);
        out.radio(1, 0, 11, -50);
        out.event(1, 0, 1, "gpio0");
        assert!(out.sampled.is_none() && out.block.is_none());
        assert!(out.radio.is_empty() && out.batch.is_empty());
    }
}
