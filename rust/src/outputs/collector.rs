// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Measures sent to the measures-collector (plans/measures-collector/ of
//! iot-lab-workspace): consumption measures gathered in blocks sent every
//! 100 ms, events and radio measures as they come. A sender thread owns
//! the connection; the queue to it holds about a minute of blocks, past
//! that blocks are dropped and a loss record tells the collector.

use std::io::{BufWriter, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::collector_protocol::{self as protocol, ConsumptionBlock, Record};
use crate::print_error;

const BLOCK_PERIOD: Duration = Duration::from_millis(100);
/// A block never holds more (u16 count of the protocol)
const BLOCK_MAX: usize = 8192;
/// Records queued for the sender: about a minute at one block each 100 ms
const QUEUE: usize = 600;
const RECONNECT_PERIOD: Duration = Duration::from_secs(1);
/// Wait for the collector to close the files at the end
const END_TIMEOUT: Duration = Duration::from_secs(10);

enum Msg {
    Record(Record),
    Stop,
}

pub struct CollectorOutput {
    tx: SyncSender<Msg>,
    sender: Option<JoinHandle<()>>,
    stopping: Arc<AtomicBool>,
    block: Option<ConsumptionBlock>,
    block_start: Instant,
    /// Measures dropped because the queue was full, not reported yet
    dropped: u64,
}

fn connect(addr: &str, hello: &Record) -> std::io::Result<BufWriter<TcpStream>> {
    let sock = TcpStream::connect(addr)?;
    sock.set_nodelay(true)?;
    let mut w = BufWriter::with_capacity(64 * 1024, sock);
    protocol::write_record(&mut w, hello)?;
    w.flush()?;
    Ok(w)
}

/// Owns the connection: records written in order, reconnection every
/// second while the collector is unreachable (records kept in the queue),
/// until the output stops: the records left are then lost
fn sender(addr: String, hello: Record, rx: Receiver<Msg>, stopping: Arc<AtomicBool>) {
    let mut conn: Option<BufWriter<TcpStream>> = None;
    let mut last_attempt: Option<Instant> = None;
    let mut reported = false;
    let mut pending: Option<Record> = None;
    loop {
        let msg = match pending.take() {
            Some(r) => Msg::Record(r),
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => Msg::Stop,
            },
        };
        let record = match msg {
            Msg::Record(r) => r,
            Msg::Stop => Record::End,
        };
        while conn.is_none() {
            if last_attempt.is_some_and(|t| t.elapsed() < RECONNECT_PERIOD) {
                thread::sleep(RECONNECT_PERIOD - last_attempt.unwrap().elapsed());
            }
            last_attempt = Some(Instant::now());
            match connect(&addr, &hello) {
                Ok(c) => conn = Some(c),
                Err(e) if !reported => {
                    print_error(&format!("collector {addr}: {e}\n"));
                    reported = true;
                }
                Err(_) => {}
            }
            if conn.is_none() && (record == Record::End || stopping.load(Ordering::Relaxed)) {
                if record != Record::End {
                    print_error(&format!(
                        "collector {addr}: unreachable at the end, measures lost\n"
                    ));
                }
                return;
            }
        }
        let w = conn.as_mut().unwrap();
        let end = record == Record::End;
        let sent = protocol::write_record(w, &record).and_then(|()| w.flush());
        if let Err(e) = sent {
            // a collector that refuses the session accepts the connection
            // then closes it: one message until a record goes through
            if !reported {
                print_error(&format!("collector {addr}: {e}\n"));
                reported = true;
            }
            conn = None;
            if stopping.load(Ordering::Relaxed) {
                print_error(&format!(
                    "collector {addr}: not reached at the end, measures lost\n"
                ));
                return;
            }
            // sent again on the next connection: its lines may be written
            // twice
            pending = Some(record);
            continue;
        }
        reported = false;
        if end {
            let sock = conn.take().unwrap().into_inner().ok();
            if let Some(mut sock) = sock {
                let _ = sock.set_read_timeout(Some(END_TIMEOUT));
                let mut ack = [0u8; 1];
                if sock.read_exact(&mut ack).is_err() || ack[0] != protocol::END {
                    print_error(&format!("collector {addr}: no answer to the end\n"));
                }
            }
            return;
        }
    }
}

impl CollectorOutput {
    /// `token`: the token of the session the site manager opened at the
    /// collector for the experiment of the node
    pub fn start(addr: &str, node: &str, stream_period_ms: u32, token: &str) -> CollectorOutput {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let hello = Record::Hello {
            version: protocol::VERSION,
            stream_period_ms,
            node: node.to_string(),
            token: token.to_string(),
        };
        let addr = addr.to_string();
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = stopping.clone();
        let sender = thread::spawn(move || sender(addr, hello, rx, flag));
        CollectorOutput {
            tx,
            sender: Some(sender),
            stopping,
            block: None,
            block_start: Instant::now(),
            dropped: 0,
        }
    }

    fn queue(&mut self, record: Record) {
        let count = match &record {
            Record::Consumption(b) => b.measures.len() as u64,
            Record::Radio { measures, .. } => measures.len() as u64,
            _ => 1,
        };
        if self.dropped > 0 {
            match self.tx.try_send(Msg::Record(Record::Loss(self.dropped))) {
                Ok(()) => self.dropped = 0,
                Err(_) => {
                    self.dropped += count;
                    return;
                }
            }
        }
        match self.tx.try_send(Msg::Record(record)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped += count
            }
        }
    }

    fn send_block(&mut self) {
        if let Some(b) = self.block.take() {
            self.queue(Record::Consumption(b));
        }
    }

    /// p, v, c NaN when not measured: the fields of the first measure of
    /// a block are the fields of the block
    pub fn consumption(&mut self, sec: u32, usec: u32, p: f64, v: f64, c: f64) {
        let fields = [p, v, c]
            .iter()
            .zip([protocol::POWER, protocol::VOLTAGE, protocol::CURRENT])
            .filter(|(x, _)| !x.is_nan())
            .fold(0, |m, (_, bit)| m | bit);
        let time_us = u64::from(sec) * 1_000_000 + u64::from(usec);
        let fits = self.block.as_ref().is_some_and(|b| {
            let base = u64::from(b.sec) * 1_000_000 + u64::from(b.usec);
            b.fields == fields
                && b.measures.len() < BLOCK_MAX
                && time_us >= base
                && time_us - base <= u64::from(u32::MAX)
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
        let values = [p, v, c]
            .into_iter()
            .filter(|x| !x.is_nan())
            .map(|x| x as f32)
            .collect();
        b.measures.push(((time_us - base) as u32, values));
    }

    pub fn radio(&mut self, sec: u32, usec: u32, channel: u32, rssi: i32) {
        self.queue(Record::Radio {
            sec,
            usec,
            measures: vec![(0, channel as u8, rssi as i8)],
        });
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
            length: length as u8,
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
    }

    /// Last block, end record, answer of the collector (files closed)
    pub fn stop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.send_block();
        if self.dropped > 0 {
            let _ = self.tx.send(Msg::Record(Record::Loss(self.dropped)));
            self.dropped = 0;
        }
        let _ = self.tx.send(Msg::Stop);
        if let Some(h) = self.sender.take() {
            let _ = h.join();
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
            let (mut s, _) = listener.accept().unwrap();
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

    #[test]
    fn collector_refusing_the_session() {
        // accepts the connections, reads the hello, closes: the output
        // must still stop, with one error message
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let mut s = s;
                let mut buf = Vec::new();
                let _ = protocol::read_record(&mut s, &mut buf);
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        });
        let mut out = CollectorOutput::start(&addr, "n", 0, "wrong");
        for i in 0..5 {
            out.consumption(1, i, f64::NAN, f64::NAN, 0.5);
            thread::sleep(Duration::from_millis(30));
        }
        out.tick();
        thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        out.stop();
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }
}
