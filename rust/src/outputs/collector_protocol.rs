// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Copy of protocol/src/lib.rs (crate iotlab-measures-protocol) of
//! iot-lab-measures-collector, replaced by a dependency once that
//! repository is published.
//!
//! Binary records sent by a gateway to the collector, one TCP connection a
//! node and experiment. A record is a type byte, a payload length (u32,
//! little endian) and the payload; integers and floats are little endian.
//!
//! | Type | Payload |
//! |------|---------|
//! | 1 hello | version u8, run u64, stream period ms u32, node: len u8 + bytes, token: len u8 + bytes |
//! | 2 consumption | base sec u32, base usec u32, fields u8 (1 power, 2 voltage, 4 current), count u16, count x (dt us u32, one f32 a field) |
//! | 3 radio | base sec u32, base usec u32, count u16, count x (dt us u32, channel u8, rssi i8) |
//! | 4 event | sec u32, usec u32, value u32, name: len u8 + bytes |
//! | 5 loss | stream u8 (0 consumption, 1 radio, 2 event, 3 sniffer), measures u64 |
//! | 6 end | (none): the collector flushes, closes the files, answers an end record |
//! | 7 sniffer | sec u32, usec u32, channel u8, rssi i8, lqi u8, crc ok u8 (0, 1), length u8 |
//! | 8 sampled consumption | base sec u32, base usec u32, period ns u64, fields u8 (1 power, 2 voltage, 4 current, 8 min and max), voltage f32, count u16, then count current f32, and with the bit 8 count min f32 and count max f32 |
//!
//! Answers of the collector, records too:
//!
//! | Type | Payload |
//! |------|---------|
//! | 9 welcome | records u64: records of the run already written, answer to the hello |
//! | 10 written | records u64: records of the run written, about each second |
//! | 11 refused | reason: len u8 + bytes: the session will never be accepted |
//!
//! The records after the hello are numbered from 1 in a run (one process
//! of the gateway, `run` is random), over its connections. The gateway
//! keeps the ones the collector did not report as written, and sends them
//! again on its next connection, after the count of the welcome. A
//! connection closed without a refused record is to be tried again: the
//! collector restarts, or has too many connections.
//!
//! The sniffer records carry what the sniffer JSON lines file holds, one
//! a packet; the packets themselves stay on the sniffer server of the
//! gateway.
//!
//! A measure of a block is dated base + dt: blocks of 100 ms of measures
//! cost 4 bytes of time and 4 bytes a value a measure.
//!
//! A sampled consumption block (PPK2) holds measures at a fixed period:
//! measure i is dated base + i x period, rounded to the us. The voltage is
//! the same for the block (the supply setpoint), the current is the only
//! value sent a measure: power and voltage are computed by the reader for
//! the fields asked. Min and max are those of the current samples
//! averaged into a measure. The arrays follow each other, each one plain
//! f32: 4 bytes a measure, 12 with the min and max.
//!
//! The token of the hello is the one the site manager gave the gateway
//! and the collector for the experiment of the node (empty on a bench).

use std::io::{self, Read, Write};

pub const VERSION: u8 = 2;
/// Largest payload accepted: a block of 65535 consumption measures
pub const MAX_PAYLOAD: u32 = 9 + 2 + 65535 * 16;

pub const HELLO: u8 = 1;
pub const CONSUMPTION: u8 = 2;
pub const RADIO: u8 = 3;
pub const EVENT: u8 = 4;
pub const LOSS: u8 = 5;
pub const END: u8 = 6;
pub const SNIFFER: u8 = 7;
pub const SAMPLED: u8 = 8;
pub const WELCOME: u8 = 9;
pub const WRITTEN: u8 = 10;
pub const REFUSED: u8 = 11;

/// Streams of the loss records
pub const CONSUMPTION_STREAM: u8 = 0;
pub const RADIO_STREAM: u8 = 1;
pub const EVENT_STREAM: u8 = 2;
pub const SNIFFER_STREAM: u8 = 3;

pub const POWER: u8 = 1;
pub const VOLTAGE: u8 = 2;
pub const CURRENT: u8 = 4;
/// Sampled consumption: min and max of the current samples of a measure
pub const MINMAX: u8 = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct ConsumptionBlock {
    pub sec: u32,
    pub usec: u32,
    pub fields: u8,
    /// (dt us, values of the fields present, in power, voltage, current order)
    pub measures: Vec<(u32, Vec<f32>)>,
}

/// Consumption measures at a fixed period (type 8)
#[derive(Debug, Clone, PartialEq)]
pub struct SampledBlock {
    pub sec: u32,
    pub usec: u32,
    pub period_ns: u64,
    /// fields asked (POWER, VOLTAGE, CURRENT), MINMAX when min and max are sent
    pub fields: u8,
    pub voltage: f32,
    pub current: Vec<f32>,
    /// empty without MINMAX, as long as `current` with it
    pub min: Vec<f32>,
    pub max: Vec<f32>,
}

impl SampledBlock {
    /// Time of measure `i`
    pub fn time(&self, i: usize) -> (u32, u32) {
        // saturating: the period comes from the network
        let ns = (i as u64).saturating_mul(self.period_ns);
        let total = u64::from(self.usec) + ns.saturating_add(500) / 1000;
        (
            self.sec.wrapping_add((total / 1_000_000) as u32),
            (total % 1_000_000) as u32,
        )
    }

    /// [power, voltage, current] of measure `i`, NaN for the fields not asked
    pub fn values(&self, i: usize) -> [f64; 3] {
        let v = f64::from(self.voltage);
        let c = f64::from(self.current[i]);
        pick(self.fields, [v * c, v, c])
    }

    /// [power min, power max, current min, current max] of measure `i`,
    /// NaN without MINMAX or for the fields not asked
    pub fn min_max(&self, i: usize) -> [f64; 4] {
        if self.fields & MINMAX == 0 {
            return [f64::NAN; 4];
        }
        let v = f64::from(self.voltage);
        let (lo, hi) = (f64::from(self.min[i]), f64::from(self.max[i]));
        let [p_lo, _, c_lo] = pick(self.fields, [v * lo, v, lo]);
        let [p_hi, _, c_hi] = pick(self.fields, [v * hi, v, hi]);
        [p_lo, p_hi, c_lo, c_hi]
    }
}

/// Values rounded to f32 as the gateway values, NaN for the fields not asked
fn pick(fields: u8, values: [f64; 3]) -> [f64; 3] {
    let mut out = [f64::NAN; 3];
    for (i, bit) in [POWER, VOLTAGE, CURRENT].into_iter().enumerate() {
        if fields & bit != 0 {
            out[i] = f64::from(values[i] as f32);
        }
    }
    out
}

fn put_f32s(out: &mut Vec<u8>, values: &[f32]) {
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    Hello {
        version: u8,
        run: u64,
        stream_period_ms: u32,
        node: String,
        token: String,
    },
    Consumption(ConsumptionBlock),
    Sampled(SampledBlock),
    Radio {
        sec: u32,
        usec: u32,
        measures: Vec<(u32, u8, i8)>,
    },
    Event {
        sec: u32,
        usec: u32,
        value: u32,
        name: String,
    },
    /// Measures of a stream the gateway could not send
    Loss {
        stream: u8,
        measures: u64,
    },
    End,
    /// Answers of the collector: records of the run written
    Welcome(u64),
    Written(u64),
    Refused(String),
    Sniffer {
        sec: u32,
        usec: u32,
        channel: u8,
        rssi: i8,
        lqi: u8,
        crc_ok: bool,
        length: u8,
    },
}

pub fn field_count(fields: u8) -> usize {
    (fields & (POWER | VOLTAGE | CURRENT)).count_ones() as usize
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let b = &s.as_bytes()[..s.len().min(255)];
    out.push(b.len() as u8);
    out.extend_from_slice(b);
}

/// Append the encoded record to `out`
pub fn encode(record: &Record, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[0; 5]);
    let kind = match record {
        Record::Hello {
            version,
            run,
            stream_period_ms,
            node,
            token,
        } => {
            out.push(*version);
            out.extend_from_slice(&run.to_le_bytes());
            out.extend_from_slice(&stream_period_ms.to_le_bytes());
            put_str(out, node);
            put_str(out, token);
            HELLO
        }
        Record::Consumption(b) => {
            out.extend_from_slice(&b.sec.to_le_bytes());
            out.extend_from_slice(&b.usec.to_le_bytes());
            out.push(b.fields);
            out.extend_from_slice(&(b.measures.len() as u16).to_le_bytes());
            for (dt, values) in &b.measures {
                out.extend_from_slice(&dt.to_le_bytes());
                for v in values {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            CONSUMPTION
        }
        Record::Sampled(b) => {
            out.extend_from_slice(&b.sec.to_le_bytes());
            out.extend_from_slice(&b.usec.to_le_bytes());
            out.extend_from_slice(&b.period_ns.to_le_bytes());
            out.push(b.fields);
            out.extend_from_slice(&b.voltage.to_le_bytes());
            out.extend_from_slice(&(b.current.len() as u16).to_le_bytes());
            put_f32s(out, &b.current);
            if b.fields & MINMAX != 0 {
                put_f32s(out, &b.min);
                put_f32s(out, &b.max);
            }
            SAMPLED
        }
        Record::Radio {
            sec,
            usec,
            measures,
        } => {
            out.extend_from_slice(&sec.to_le_bytes());
            out.extend_from_slice(&usec.to_le_bytes());
            out.extend_from_slice(&(measures.len() as u16).to_le_bytes());
            for (dt, channel, rssi) in measures {
                out.extend_from_slice(&dt.to_le_bytes());
                out.push(*channel);
                out.push(*rssi as u8);
            }
            RADIO
        }
        Record::Event {
            sec,
            usec,
            value,
            name,
        } => {
            out.extend_from_slice(&sec.to_le_bytes());
            out.extend_from_slice(&usec.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
            put_str(out, name);
            EVENT
        }
        Record::Loss { stream, measures } => {
            out.push(*stream);
            out.extend_from_slice(&measures.to_le_bytes());
            LOSS
        }
        Record::End => END,
        Record::Welcome(n) => {
            out.extend_from_slice(&n.to_le_bytes());
            WELCOME
        }
        Record::Written(n) => {
            out.extend_from_slice(&n.to_le_bytes());
            WRITTEN
        }
        Record::Refused(reason) => {
            put_str(out, reason);
            REFUSED
        }
        Record::Sniffer {
            sec,
            usec,
            channel,
            rssi,
            lqi,
            crc_ok,
            length,
        } => {
            out.extend_from_slice(&sec.to_le_bytes());
            out.extend_from_slice(&usec.to_le_bytes());
            out.extend_from_slice(&[*channel, *rssi as u8, *lqi, u8::from(*crc_ok), *length]);
            SNIFFER
        }
    };
    let len = (out.len() - start - 5) as u32;
    out[start] = kind;
    out[start + 1..start + 5].copy_from_slice(&len.to_le_bytes());
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Reader of a payload, every read checked against its length
struct Payload<'a> {
    data: &'a [u8],
}

impl Payload<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.data.len() < n {
            return Err(invalid("record shorter than its content"));
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn f32s(&mut self, count: usize) -> io::Result<Vec<f32>> {
        let (values, _) = self.take(4 * count)?.as_chunks::<4>();
        Ok(values.iter().map(|b| f32::from_le_bytes(*b)).collect())
    }
    fn string(&mut self) -> io::Result<String> {
        let n = self.u8()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    fn end(&self) -> io::Result<()> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(invalid("record longer than its content"))
        }
    }
}

/// Decode one payload of type `kind`
pub fn decode(kind: u8, data: &[u8]) -> io::Result<Record> {
    let mut p = Payload { data };
    let record = match kind {
        HELLO => Record::Hello {
            version: p.u8()?,
            run: p.u64()?,
            stream_period_ms: p.u32()?,
            node: p.string()?,
            token: p.string()?,
        },
        CONSUMPTION => {
            let (sec, usec, fields) = (p.u32()?, p.u32()?, p.u8()?);
            let count = p.u16()? as usize;
            let n = field_count(fields);
            let mut measures = Vec::with_capacity(count);
            for _ in 0..count {
                let dt = p.u32()?;
                let mut values = Vec::with_capacity(n);
                for _ in 0..n {
                    values.push(p.f32()?);
                }
                measures.push((dt, values));
            }
            Record::Consumption(ConsumptionBlock {
                sec,
                usec,
                fields,
                measures,
            })
        }
        SAMPLED => {
            let (sec, usec, period_ns) = (p.u32()?, p.u32()?, p.u64()?);
            let (fields, voltage) = (p.u8()?, p.f32()?);
            let count = p.u16()? as usize;
            let current = p.f32s(count)?;
            let (min, max) = if fields & MINMAX != 0 {
                (p.f32s(count)?, p.f32s(count)?)
            } else {
                (Vec::new(), Vec::new())
            };
            Record::Sampled(SampledBlock {
                sec,
                usec,
                period_ns,
                fields,
                voltage,
                current,
                min,
                max,
            })
        }
        RADIO => {
            let (sec, usec) = (p.u32()?, p.u32()?);
            let count = p.u16()? as usize;
            let mut measures = Vec::with_capacity(count);
            for _ in 0..count {
                measures.push((p.u32()?, p.u8()?, p.u8()? as i8));
            }
            Record::Radio {
                sec,
                usec,
                measures,
            }
        }
        EVENT => Record::Event {
            sec: p.u32()?,
            usec: p.u32()?,
            value: p.u32()?,
            name: p.string()?,
        },
        LOSS => Record::Loss {
            stream: match p.u8()? {
                s if s <= SNIFFER_STREAM => s,
                s => return Err(invalid(format!("loss of stream {s}"))),
            },
            measures: p.u64()?,
        },
        END => Record::End,
        WELCOME => Record::Welcome(p.u64()?),
        WRITTEN => Record::Written(p.u64()?),
        REFUSED => Record::Refused(p.string()?),
        SNIFFER => Record::Sniffer {
            sec: p.u32()?,
            usec: p.u32()?,
            channel: p.u8()?,
            rssi: p.u8()? as i8,
            lqi: p.u8()?,
            crc_ok: match p.u8()? {
                0 => false,
                1 => true,
                v => return Err(invalid(format!("sniffer crc {v}"))),
            },
            length: p.u8()?,
        },
        _ => return Err(invalid(format!("unknown record type {kind}"))),
    };
    p.end()?;
    Ok(record)
}

/// Read the next record; None at the end of the stream between records.
/// Err for a record cut or of an unknown type: a reader of files stops at
/// the first one, and skips the others (BINARY.md)
pub fn read_record(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<Option<Record>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head[..1]) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    r.read_exact(&mut head[1..])?;
    let len = u32::from_le_bytes(head[1..].try_into().unwrap());
    if len > MAX_PAYLOAD {
        return Err(invalid(format!("record of {len} bytes")));
    }
    buf.resize(len as usize, 0);
    r.read_exact(buf)?;
    decode(head[0], buf).map(Some)
}

pub fn write_record(w: &mut impl Write, record: &Record) -> io::Result<()> {
    let mut out = Vec::new();
    encode(record, &mut out);
    w.write_all(&out)
}

/// Time of measure `dt` us after the base time
pub fn add_us(sec: u32, usec: u32, dt: u32) -> (u32, u32) {
    let total = u64::from(usec) + u64::from(dt);
    (
        sec.wrapping_add((total / 1_000_000) as u32),
        (total % 1_000_000) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records() -> Vec<Record> {
        vec![
            Record::Hello {
                version: VERSION,
                run: 0x0123_4567_89ab_cdef,
                stream_period_ms: 100,
                node: "m3-1".into(),
                token: "k3Y".into(),
            },
            Record::Consumption(ConsumptionBlock {
                sec: 1797633824,
                usec: 999_990,
                fields: POWER | CURRENT,
                measures: vec![(0, vec![0.1, 0.03]), (560, vec![0.2, f32::NAN])],
            }),
            Record::Sampled(sampled(POWER | CURRENT | MINMAX)),
            Record::Sampled(sampled(VOLTAGE)),
            Record::Radio {
                sec: 5,
                usec: 6,
                measures: vec![(0, 11, -91), (100, 26, 3)],
            },
            Record::Event {
                sec: 7,
                usec: 8,
                value: 1,
                name: "gpio3".into(),
            },
            Record::Loss {
                stream: EVENT_STREAM,
                measures: 1 << 40,
            },
            Record::Welcome(3),
            Record::Written(1 << 33),
            Record::Refused("no session".into()),
            Record::Sniffer {
                sec: 9,
                usec: 10,
                channel: 26,
                rssi: -37,
                lqi: 255,
                crc_ok: true,
                length: 127,
            },
            Record::End,
        ]
    }

    fn sampled(fields: u8) -> SampledBlock {
        let minmax = fields & MINMAX != 0;
        SampledBlock {
            sec: 1797633824,
            usec: 999_990,
            period_ns: 99_999_700,
            fields,
            voltage: 3.0,
            current: vec![0.001, 0.25, f32::NAN],
            min: if minmax {
                vec![0.0005, 0.2, 0.1]
            } else {
                vec![]
            },
            max: if minmax {
                vec![0.002, 0.3, 0.4]
            } else {
                vec![]
            },
        }
    }

    #[test]
    fn sampled_layout() {
        let mut out = Vec::new();
        let mut b = sampled(CURRENT);
        b.current = vec![
            f32::from_le_bytes([1, 2, 3, 4]),
            f32::from_le_bytes([5, 6, 7, 8]),
        ];
        encode(&Record::Sampled(b), &mut out);
        assert_eq!(out[0], SAMPLED);
        assert_eq!(out.len(), 5 + 23 + 8);
        assert_eq!(&out[5 + 23..], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn sampled_four_bytes_a_measure_twelve_with_min_max() {
        let size = |fields: u8, n: usize| {
            let mut b = sampled(fields);
            b.current = vec![0.5; n];
            if fields & MINMAX != 0 {
                b.min = vec![0.4; n];
                b.max = vec![0.6; n];
            }
            let mut out = Vec::new();
            encode(&Record::Sampled(b), &mut out);
            out.len()
        };
        assert_eq!(
            size(CURRENT | POWER | VOLTAGE, 101) - size(CURRENT | POWER | VOLTAGE, 100),
            4
        );
        assert_eq!(
            size(CURRENT | MINMAX, 101) - size(CURRENT | MINMAX, 100),
            12
        );
    }

    #[test]
    fn sampled_times_and_values() {
        let b = sampled(POWER | CURRENT | MINMAX);
        assert_eq!(b.time(0), (1797633824, 999_990));
        // 99.9997 ms a measure, rounded to the us
        assert_eq!(b.time(1), (1797633825, 99_990));
        assert_eq!(b.time(2), (1797633825, 199_989));
        let [p, v, c] = b.values(1);
        assert_eq!((p, c), (0.75, 0.25));
        assert!(v.is_nan());
        let [p_lo, p_hi, c_lo, c_hi] = b.min_max(1);
        assert_eq!((c_lo, c_hi), (f64::from(0.2f32), f64::from(0.3f32)));
        assert_eq!(p_lo, f64::from((3.0 * f64::from(0.2f32)) as f32));
        assert_eq!(p_hi, f64::from((3.0 * f64::from(0.3f32)) as f32));
        assert!(sampled(CURRENT).min_max(0).iter().all(|x| x.is_nan()));
    }

    #[test]
    fn sampled_truncated() {
        let mut out = Vec::new();
        encode(&Record::Sampled(sampled(CURRENT | MINMAX)), &mut out);
        assert!(decode(SAMPLED, &out[5..out.len() - 1]).is_err());
    }

    #[test]
    fn sniffer_crc_flag_checked() {
        let mut out = Vec::new();
        encode(
            &Record::Sniffer {
                sec: 0,
                usec: 0,
                channel: 11,
                rssi: 0,
                lqi: 0,
                crc_ok: false,
                length: 5,
            },
            &mut out,
        );
        assert_eq!(out.len(), 5 + 13);
        out[5 + 11] = 2;
        assert!(decode(SNIFFER, &out[5..]).is_err());
    }

    #[test]
    fn round_trip() {
        let mut bytes = Vec::new();
        for r in records() {
            encode(&r, &mut bytes);
        }
        let mut reader = &bytes[..];
        let mut buf = Vec::new();
        let mut decoded = Vec::new();
        while let Some(r) = read_record(&mut reader, &mut buf).unwrap() {
            decoded.push(r);
        }
        // NaN != NaN: compare the debug text
        assert_eq!(format!("{decoded:?}"), format!("{:?}", records()));
    }

    #[test]
    fn eight_bytes_a_current_measure() {
        let block = |n: usize| {
            let mut out = Vec::new();
            let measures = (0..n).map(|i| (i as u32 * 140, vec![0.5f32])).collect();
            encode(
                &Record::Consumption(ConsumptionBlock {
                    sec: 0,
                    usec: 0,
                    fields: CURRENT,
                    measures,
                }),
                &mut out,
            );
            out.len()
        };
        assert_eq!(block(101) - block(100), 8);
    }

    #[test]
    fn malformed() {
        assert!(decode(EVENT, &[0; 3]).is_err());
        assert!(decode(LOSS, &[0; 8]).is_err());
        assert!(decode(LOSS, &[4, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(decode(12, &[]).is_err());
        assert!(decode(SAMPLED, &[0; 22]).is_err());
        // more than its content
        assert!(decode(END, &[0]).is_err());
        assert!(decode(WRITTEN, &[0; 9]).is_err());
        let mut short: &[u8] = &[HELLO, 10, 0, 0, 0, 1];
        assert!(read_record(&mut short, &mut Vec::new()).is_err());
        let mut huge: &[u8] = &[CONSUMPTION, 0xff, 0xff, 0xff, 0xff];
        assert!(read_record(&mut huge, &mut Vec::new()).is_err());
    }

    #[test]
    fn time_carry() {
        assert_eq!(add_us(10, 999_990, 20), (11, 10));
        assert_eq!(add_us(10, 0, 2_500_000), (12, 500_000));
    }
}
