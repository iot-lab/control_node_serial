// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Frames of the control node: measures, configuration ACKs and command
//! answers, decoded and sent to the outputs

use std::sync::{Arc, Mutex};

use crate::commands::{SetTimeRef, answer_message};
use crate::constants::*;
use crate::outputs::Outputs;
use crate::sniffer::SnifferServer;
use crate::time::TimeVal;
use crate::{print_error, print_msg};

/// 1970 - 1900 in seconds (NTP time of the ZEP header)
const JAN_1970: u32 = 2_208_988_800;

/// Consumption values in the frames, from the last configuration ACK
#[derive(Default)]
struct ConsumptionConfig {
    p: bool,
    v: bool,
    c: bool,
    meas_len: usize,
}

pub struct Decoder {
    pub outputs: Arc<Mutex<Outputs>>,
    pub sniffer: Option<Arc<SnifferServer>>,
    pub set_time: SetTimeRef,
    consumption: ConsumptionConfig,
}

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn u32_be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn f32_le(b: &[u8]) -> f32 {
    f32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl Decoder {
    pub fn new(
        outputs: Arc<Mutex<Outputs>>,
        sniffer: Option<Arc<SnifferServer>>,
        set_time: SetTimeRef,
    ) -> Self {
        Decoder {
            outputs,
            sniffer,
            set_time,
            consumption: ConsumptionConfig::default(),
        }
    }

    /// A frame of `len` bytes in `data` (the parser buffer)
    pub fn decode(&mut self, data: &[u8; 256], len: usize) {
        let pkt_type = data[0];
        let ret = if pkt_type & ASYNC_FRAME_MASK == ASYNC_FRAME_MASK {
            self.handle_measure(data, len)
        } else {
            match answer_message(&data[..len]) {
                Ok(msg) => {
                    print_msg(&msg);
                    0
                }
                Err(-3) => {
                    print_error(&format!(
                        "invalid answer: {:02X} {:02X}\n",
                        data[0], data[1]
                    ));
                    -3
                }
                Err(code) => code,
            }
        };
        if ret != 0 {
            print_error(&format!(
                "Error in decode packet: ret {ret}: len {len} - 0x{:02X} 0x{:02X}\n",
                data[0], data[1]
            ));
        }
    }

    fn handle_measure(&mut self, data: &[u8; 256], len: usize) -> i32 {
        match data[0] {
            ACK_FRAME => self.handle_ack(data),
            RADIO_SNIFFER_FRAME => self.handle_sniffer(data, len),
            CONSUMPTION_FRAME => {
                let size = self.consumption.meas_len;
                self.handle_values(data, len, size, "consumption");
            }
            RADIO_MEAS_FRAME => self.handle_values(data, len, 2, "radio"),
            EVENT_FRAME => self.handle_values(data, len, 8, "event"),
            _ => return -1,
        }
        0
    }

    /// Frames with several values: type, count, base seconds, then for
    /// each value its microseconds and the value
    fn handle_values(&mut self, data: &[u8; 256], len: usize, meas_size: usize, name: &str) {
        let count = data[1] as usize;
        let expected = 2 + 4 + count * (4 + meas_size);
        if len != expected {
            print_error(&format!(
                "Invalid {name} pkt len: {len} != expected {expected}\n"
            ));
            return;
        }
        let t_ref_s = u32_le(&data[2..]);
        let mut outputs = self.outputs.lock().unwrap();
        for i in 0..count {
            let at = 6 + i * (4 + meas_size);
            let t_us = u32_le(&data[at..]);
            let sec = t_ref_s.wrapping_add(t_us / 1_000_000);
            let usec = t_us % 1_000_000;
            let m = &data[at + 4..at + 4 + meas_size];
            match data[0] {
                CONSUMPTION_FRAME => {
                    let mut vals = m.as_chunks::<4>().0.iter().map(|b| f32_le(b) as f64);
                    let cfg = &self.consumption;
                    let p = if cfg.p {
                        vals.next().unwrap_or(f64::NAN)
                    } else {
                        f64::NAN
                    };
                    let v = if cfg.v {
                        vals.next().unwrap_or(f64::NAN)
                    } else {
                        f64::NAN
                    };
                    let c = if cfg.c {
                        vals.next().unwrap_or(f64::NAN)
                    } else {
                        f64::NAN
                    };
                    outputs.consumption(sec, usec, p, v, c);
                }
                RADIO_MEAS_FRAME => outputs.radio(sec, usec, m[0] as u32, m[1] as i8 as i32),
                _ => {
                    let value = u32_le(m);
                    let source = u32_le(&m[4..]);
                    // source 0 is the PPS, source n the control node line
                    // n, named gpio<n-1> as in the profiles
                    let name = if source == GPIO_SOURCE_PPS {
                        "pps".to_string()
                    } else {
                        format!("gpio{}", source.wrapping_sub(1))
                    };
                    outputs.event(sec, usec, value, &name);
                }
            }
        }
    }

    fn handle_sniffer(&mut self, data: &[u8; 256], len: usize) {
        let zep = &data[1..];
        let mut expected = 1 + 32;
        if len < expected {
            print_error(&format!("Invalid sniff pkt len: {len} < {expected}(len)\n"));
            return;
        }
        let pkt_len = zep[31];
        expected += pkt_len as usize;
        if len != expected {
            print_error(&format!(
                "Invalid sniff pkt len: {len} != {expected}(payload)\n"
            ));
            return;
        }
        // the length counts the 2 bytes of the FCS: shorter is a corrupted
        // frame
        if pkt_len < 2 {
            print_error(&format!("Invalid sniff pkt len: {pkt_len} < 2(frame)\n"));
            return;
        }
        // ZEP header and frame: the C code sent one more byte (len counts
        // the frame type byte)
        if let Some(sniffer) = &self.sniffer {
            sniffer.send_packet(&zep[..len - 1]);
        }
        let channel = zep[4] as u32;
        let lqi = zep[8] as u32;
        let rssi = zep[23] as i8 as i32;
        let sec = u32_be(&zep[9..]).wrapping_sub(JAN_1970);
        let usec = ((u32_be(&zep[13..]) as u64 * 1_000_000) >> 32) as u32;
        let length = u32::from(pkt_len) - 2;
        self.outputs
            .lock()
            .unwrap()
            .sniffer(sec, usec, channel, rssi, lqi, true, length);
    }

    fn handle_ack(&mut self, data: &[u8; 256]) {
        let ack_type = data[1];
        let config = data[2];
        match ack_type {
            SET_TIME => {
                let sent = self.set_time.lock().unwrap().take().unwrap_or_default();
                let diff = TimeVal::subtract(TimeVal::now(), sent);
                print_msg(&format!(
                    "config_ack set_time {}.{:06}\n",
                    diff.sec, diff.usec
                ));
            }
            CONFIG_CONSUMPTION => {
                print_msg("config_ack config_consumption_measure\n");
                let (p, v, c) = (
                    config & MEASURE_POWER != 0,
                    config & MEASURE_VOLTAGE != 0,
                    config & MEASURE_CURRENT != 0,
                );
                self.consumption = ConsumptionConfig {
                    p,
                    v,
                    c,
                    meas_len: 4 * (p as usize + v as usize + c as usize),
                };
            }
            CONFIG_RADIO_STOP => print_msg("config_ack config_radio_stop\n"),
            CONFIG_RADIO_MEAS => print_msg("config_ack config_radio_measure\n"),
            _ => print_error(&format!("Unkown ACK frame 0x{ack_type:02x}\n")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outputs::json::JsonOutputs;

    /// Sniffer frame of a ZEP header and a frame of `pkt_len` bytes
    fn sniffer_frame(pkt_len: u8) -> ([u8; 256], usize) {
        let mut data = [0u8; 256];
        data[0] = RADIO_SNIFFER_FRAME;
        let zep = &mut data[1..];
        zep[4] = 26;
        zep[8] = 255;
        zep[9..13].copy_from_slice(&(JAN_1970 + 10).to_be_bytes());
        zep[23] = (-40i8) as u8;
        zep[31] = pkt_len;
        (data, 1 + 32 + pkt_len as usize)
    }

    #[test]
    fn sniffer_length_below_2_dropped() {
        let dir = std::env::temp_dir().join(format!("cns-measures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl").to_string_lossy().into_owned();
        let json = JsonOutputs::start(&[None, None, None, Some(path.clone())], None, 0).unwrap();
        let outputs = Arc::new(Mutex::new(Outputs {
            json: Some(json),
            ..Default::default()
        }));
        let mut decoder = Decoder::new(outputs.clone(), None, Arc::new(Mutex::new(None)));
        for pkt_len in [0, 1, 2] {
            let (data, len) = sniffer_frame(pkt_len);
            decoder.decode(&data, len);
        }
        outputs.lock().unwrap().stop();
        let lines = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(lines.lines().count(), 1, "{lines}");
        assert!(lines.contains("\"length\":0"), "{lines}");
    }

    /// The packet for the sniffer tools: ZEP header and frame, without the
    /// type of the control node frame nor a byte more
    #[test]
    fn sniffed_packet_served() {
        let (port, server) = crate::sniffer::tests::server();
        let mut client = crate::sniffer::tests::client(port, &server);
        let outputs = Arc::new(Mutex::new(Outputs::default()));
        let mut decoder = Decoder::new(outputs, Some(server), Arc::new(Mutex::new(None)));
        let mut expected = Vec::new();
        for psdu in [&b"\x41\x98abc"[..], b"\x41\x98de"] {
            let (mut data, len) = sniffer_frame(psdu.len() as u8);
            data[33..33 + psdu.len()].copy_from_slice(psdu);
            // what follows in the buffer of the parser
            data[len] = 0xee;
            decoder.decode(&data, len);
            expected.extend_from_slice(&data[1..33]);
            expected.extend_from_slice(psdu);
        }
        let mut got = vec![0; expected.len()];
        std::io::Read::read_exact(&mut client, &mut got).unwrap();
        assert_eq!(got, expected);
        client.set_nonblocking(true).unwrap();
        assert!(std::io::Read::read(&mut client, &mut [0; 1]).is_err());
    }
}
