// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Outputs of the measures: OML files, JSON lines files and streaming, and
//! the measures printed on stderr in debug mode

pub mod collector;
pub mod collector_protocol;
pub mod json;
pub mod oml;

use std::net::Ipv4Addr;

use crate::numfmt::fmt_f;
use crate::print_error;

/// Message of an OS error as strerror (without Rust's " (os error n)")
pub fn strerror(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        // SAFETY: strerror returns a static string for any errno
        Some(code) => unsafe { std::ffi::CStr::from_ptr(libc::strerror(code)) }
            .to_string_lossy()
            .into_owned(),
        None => e.to_string(),
    }
}

pub const COLLECTOR_TOKEN_ENV: &str = "IOTLAB_COLLECTOR_TOKEN";

/// Consumption measure of a PPK2, one of a series at a fixed period
#[derive(Clone, Debug, PartialEq)]
pub struct SampledMeasure {
    pub sec: u32,
    pub usec: u32,
    /// Time to the next measure
    pub period_ns: u64,
    /// Values asked (collector_protocol POWER, VOLTAGE, CURRENT), MINMAX
    /// for the min and max of the samples of the measure
    pub fields: u8,
    /// Supply voltage (V)
    pub voltage: f32,
    /// Mean, min and max of the current samples (A)
    pub current: f32,
    pub min: f32,
    pub max: f32,
}

impl SampledMeasure {
    /// Block of this measure alone: its values computed as the collector
    /// does, so that the files are the same written here or there
    fn block(&self) -> collector_protocol::SampledBlock {
        collector_protocol::SampledBlock {
            sec: self.sec,
            usec: self.usec,
            period_ns: self.period_ns,
            fields: self.fields,
            voltage: self.voltage,
            current: vec![self.current],
            min: vec![self.min],
            max: vec![self.max],
        }
    }
}

#[derive(Default)]
pub struct Outputs {
    pub oml: Option<oml::OmlOutputs>,
    pub json: Option<json::JsonOutputs>,
    pub collector: Option<collector::CollectorOutput>,
    pub print: bool,
}

fn print_measure(msg: &str) {
    crate::print_msg(&format!("measures_debug: {msg}"));
}

impl Outputs {
    /// Start the outputs. An OML error is printed and OML left out, as in
    /// the C code; Err if a JSON output can't be started.
    #[allow(clippy::result_unit_err)] // the error is printed
    pub fn start(
        print: bool,
        oml_config_path: Option<&str>,
        json_paths: &[Option<String>; 4],
        socket_addr: Option<&str>,
        period_ms: u32,
    ) -> Result<Outputs, ()> {
        let oml = oml_config_path.and_then(|path| {
            let config = std::fs::read_to_string(path)
                .map_err(|e| strerror(&e))
                .and_then(|xml| oml::OmlConfig::parse(&xml));
            match config.and_then(|c| oml::OmlOutputs::start(&c).map_err(|e| strerror(&e))) {
                Ok(o) => Some(o),
                Err(e) => {
                    print_error(&format!("omlc_init failed: -1: {e}\n"));
                    None
                }
            }
        });
        let json = json::JsonOutputs::start(json_paths, socket_addr, period_ms)?;
        Ok(Outputs {
            oml,
            json: Some(json),
            collector: None,
            print,
        })
    }

    /// Measures also sent to the measures-collector at `addr`, with the
    /// session token of the environment variable COLLECTOR_TOKEN_ENV (not
    /// an option: the command lines of the processes are public), from the
    /// address `source`
    pub fn add_collector(
        &mut self,
        addr: &str,
        node: &str,
        stream_period_ms: u32,
        source: Option<Ipv4Addr>,
    ) {
        let token = std::env::var(COLLECTOR_TOKEN_ENV).unwrap_or_default();
        self.collector = Some(collector::CollectorOutput::start(
            addr,
            node,
            stream_period_ms,
            &token,
            source,
        ));
    }

    /// Periodic work without measures (collector blocks)
    pub fn tick(&mut self) {
        if let Some(c) = &mut self.collector {
            c.tick();
        }
    }

    pub fn stop(&mut self) {
        if let Some(oml) = &mut self.oml {
            oml.flush();
        }
        self.oml = None;
        if let Some(json) = &mut self.json {
            json.stop();
        }
        self.json = None;
        if let Some(c) = &mut self.collector {
            c.stop();
        }
        self.collector = None;
        self.print = false;
    }

    pub fn consumption(&mut self, sec: u32, usec: u32, p: f64, v: f64, c: f64) {
        if let Some(oml) = &mut self.oml {
            oml.consumption(sec, usec, p, v, c);
        }
        if self.print {
            print_measure(&format!(
                "consumption_measure {sec}.{usec:06} {} {} {}\n",
                fmt_f(p),
                fmt_f(v),
                fmt_f(c)
            ));
        }
        if let Some(json) = &mut self.json {
            json.consumption(sec, usec, p, v, c);
        }
        if let Some(col) = &mut self.collector {
            col.consumption(sec, usec, p, v, c);
        }
    }

    /// PPK2 measure: power and voltage computed from the current and the
    /// supply voltage; the min and max in the JSON lines and the collector
    /// only (not in OML)
    pub fn sampled(&mut self, m: &SampledMeasure) {
        let b = m.block();
        let [p, v, c] = b.values(0);
        let mm = b.min_max(0);
        if let Some(oml) = &mut self.oml {
            oml.consumption(m.sec, m.usec, p, v, c);
        }
        if self.print {
            print_measure(&format!(
                "consumption_measure {}.{:06} {} {} {}\n",
                m.sec,
                m.usec,
                fmt_f(p),
                fmt_f(v),
                fmt_f(c)
            ));
        }
        if let Some(json) = &mut self.json {
            json.consumption_min_max(m.sec, m.usec, [p, v, c], mm);
        }
        if let Some(col) = &mut self.collector {
            col.sampled(m);
        }
    }

    pub fn radio(&mut self, sec: u32, usec: u32, channel: u32, rssi: i32) {
        if let Some(oml) = &mut self.oml {
            oml.radio(sec, usec, channel, rssi);
        }
        if self.print {
            print_measure(&format!("radio_measure {sec}.{usec:06} {channel} {rssi}\n"));
        }
        if let Some(json) = &mut self.json {
            json.radio(sec, usec, channel, rssi);
        }
        if let Some(col) = &mut self.collector {
            col.radio(sec, usec, channel, rssi);
        }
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
        if let Some(oml) = &mut self.oml {
            oml.sniffer(sec, usec, channel, rssi, lqi, crc_ok, length);
        }
        if self.print {
            let crc = if crc_ok { "crc_ok" } else { "crc_error" };
            print_measure(&format!(
                "sniffer {sec}.{usec:06} {channel} {rssi} {lqi} {crc} {length}\n"
            ));
        }
        if let Some(json) = &mut self.json {
            json.sniffer(sec, usec, channel, rssi, lqi, crc_ok, length);
        }
        if let Some(col) = &mut self.collector {
            col.sniffer(sec, usec, channel, rssi, lqi, crc_ok, length);
        }
    }

    pub fn event(&mut self, sec: u32, usec: u32, value: u32, name: &str) {
        if let Some(oml) = &mut self.oml {
            oml.event(sec, usec, value, name);
        }
        if self.print {
            print_measure(&format!("event {sec}.{usec:06} {value} {name}\n"));
        }
        if let Some(json) = &mut self.json {
            json.event(sec, usec, value, name);
        }
        if let Some(col) = &mut self.collector {
            col.event(sec, usec, value, name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reader of the control node may still have measures at the stop
    #[test]
    fn measures_after_the_stop_left_out() {
        let dir = std::env::temp_dir().join(format!("cns-outputs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let files = ["c", "r", "e", "s"].map(|name| Some(path(name)));
        let mut out = Outputs::start(true, None, &files, None, 0).unwrap();
        let measures = |out: &mut Outputs, sec: u32| {
            out.consumption(sec, 0, 1.0, 2.0, 0.5);
            out.sampled(&SampledMeasure {
                sec,
                usec: 1,
                period_ns: 1000,
                fields: collector_protocol::CURRENT,
                voltage: 3.0,
                current: 0.5,
                min: 0.5,
                max: 0.5,
            });
            out.radio(sec, 0, 11, -70);
            out.sniffer(sec, 0, 26, -37, 255, true, 24);
            out.event(sec, 0, 1, "gpio0");
            out.tick();
        };
        measures(&mut out, 1);
        out.stop();
        measures(&mut out, 2);
        out.stop();
        for (file, lines) in files.iter().flatten().zip([2, 1, 1, 1]) {
            let text = std::fs::read_to_string(file).unwrap();
            assert_eq!(text.lines().count(), lines, "{text}");
            assert!(!text.contains("\"timestamp_s\":2"), "{text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn oml_configuration_that_is_not_text() {
        let path = std::env::temp_dir().join(format!("cns-notxml-{}", std::process::id()));
        std::fs::write(&path, b"\xff\xfe").unwrap();
        let out = Outputs::start(false, path.to_str(), &Default::default(), None, 0).unwrap();
        assert!(out.oml.is_none());
        std::fs::remove_file(&path).unwrap();
    }
}
