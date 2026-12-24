// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! OML files in the text encoding of liboml2, configured by the OML XML
//! file the gateway writes:
//!
//! ```text
//! <omlc id='m3_1' exp_id='42'>
//!   <collect url='file:/path/consumption.oml' encoding='text'>
//!     <stream name="consumption" mp="consumption" samples='1' />
//!   </collect>
//!   ...
//! </omlc>
//! ```
//!
//! A file starts with a header (protocol, domain, start time, sender, the
//! schemas of its streams), then one line per measure: time since the
//! start, schema index, sequence number, the values, tab separated.

use std::fs::File;
use std::io::{BufWriter, Write};

use crate::numfmt::fmt_f;
use crate::time::{TimeVal, monotonic_s};

pub const APP_NAME: &str = "control_node_measures";
const FLUSH_PERIOD_S: i64 = 1;

/// Measurement points, in their registration order: the schema index of
/// a stream is the index of its measurement point plus one
pub const MPS: [(&str, &str); 4] = [
    (
        "consumption",
        "timestamp_s:uint32 timestamp_us:uint32 power:double voltage:double current:double",
    ),
    (
        "radio",
        "timestamp_s:uint32 timestamp_us:uint32 channel:uint32 rssi:int32",
    ),
    (
        "sniffer",
        "timestamp_s:uint32 timestamp_us:uint32 channel:uint32 rssi:int32 lqi:uint32 crc_ok:bool length:uint32",
    ),
    (
        "event",
        "timestamp_s:uint32 timestamp_us:uint32 value:uint32 name:string",
    ),
];
const METADATA_SCHEMA: &str =
    "schema: 0 _experiment_metadata subject:string key:string value:string \n";

#[derive(Debug, PartialEq)]
pub struct StreamConfig {
    pub name: String,
    pub mp: String,
}

#[derive(Debug, PartialEq)]
pub struct CollectConfig {
    pub path: String,
    pub streams: Vec<StreamConfig>,
}

#[derive(Debug, PartialEq)]
pub struct OmlConfig {
    pub id: String,
    pub exp_id: String,
    pub collects: Vec<CollectConfig>,
}

/// Attribute `name` of a tag body (`omlc id='x' exp_id="y"`)
fn attr(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    while let Some(i) = rest.find(name) {
        let before_ok = i == 0 || rest.as_bytes()[i - 1].is_ascii_whitespace();
        let after = rest[i + name.len()..].trim_start();
        if before_ok && let Some(after) = after.strip_prefix('=') {
            let after = after.trim_start();
            let quote = after.chars().next()?;
            if quote == '\'' || quote == '"' {
                let end = after[1..].find(quote)?;
                return Some(after[1..1 + end].to_string());
            }
        }
        rest = &rest[i + name.len()..];
    }
    None
}

/// The tags of the configuration (`<...>` bodies), comments left out
fn tags(xml: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        if rest[start..].starts_with("<!--") {
            match rest[start..].find("-->") {
                Some(end) => rest = &rest[start + end + 3..],
                None => break,
            }
            continue;
        }
        match rest[start..].find('>') {
            Some(end) => {
                out.push(rest[start + 1..start + end].trim());
                rest = &rest[start + end + 1..];
            }
            None => break,
        }
    }
    out
}

impl OmlConfig {
    pub fn parse(xml: &str) -> Result<OmlConfig, String> {
        let mut config: Option<OmlConfig> = None;
        for tag in tags(xml) {
            let name = tag.split_whitespace().next().unwrap_or("");
            match name {
                "omlc" => {
                    config = Some(OmlConfig {
                        id: attr(tag, "id").unwrap_or_default(),
                        exp_id: attr(tag, "exp_id")
                            .or_else(|| attr(tag, "domain"))
                            .unwrap_or_default(),
                        collects: Vec::new(),
                    })
                }
                "collect" => {
                    let c = config.as_mut().ok_or("collect outside omlc")?;
                    let url = attr(tag, "url").ok_or("collect without url")?;
                    let path = url
                        .strip_prefix("file:")
                        .ok_or(format!("unsupported url '{url}'"))?;
                    let encoding = attr(tag, "encoding").unwrap_or_else(|| "text".into());
                    if encoding != "text" {
                        return Err(format!("unsupported encoding '{encoding}'"));
                    }
                    c.collects.push(CollectConfig {
                        path: path.to_string(),
                        streams: Vec::new(),
                    });
                }
                "stream" => {
                    let c = config.as_mut().ok_or("stream outside omlc")?;
                    let collect = c.collects.last_mut().ok_or("stream outside collect")?;
                    let mp = attr(tag, "mp").ok_or("stream without mp")?;
                    if !MPS.iter().any(|(n, _)| *n == mp) {
                        return Err(format!("unknown measurement point '{mp}'"));
                    }
                    let name = attr(tag, "name").unwrap_or_else(|| mp.clone());
                    collect.streams.push(StreamConfig { name, mp });
                }
                _ => {}
            }
        }
        config.ok_or_else(|| "no omlc element".to_string())
    }
}

struct Stream {
    mp: usize,
    seqno: u32,
}

/// A file is created, header included, at its first measure. A stream
/// without measures leaves no file; liboml2 leaves an empty one, that the
/// gateway removes
struct Writer {
    path: String,
    header: String,
    file: Option<BufWriter<File>>,
    failed: bool,
    streams: Vec<Stream>,
}

impl Writer {
    fn write(&mut self, line: &str) {
        if self.file.is_none() && !self.failed {
            match File::create(&self.path) {
                Ok(f) => {
                    let mut f = BufWriter::with_capacity(4096, f);
                    let _ = f.write_all(self.header.as_bytes());
                    self.file = Some(f);
                }
                Err(e) => {
                    self.failed = true;
                    crate::print_error(&format!(
                        "OML file {}: {}\n",
                        self.path,
                        crate::outputs::strerror(&e)
                    ));
                }
            }
        }
        if let Some(f) = &mut self.file {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

pub struct OmlOutputs {
    writers: Vec<Writer>,
    start: f64,
    last_flush: i64,
}

impl OmlOutputs {
    pub fn start(config: &OmlConfig) -> std::io::Result<OmlOutputs> {
        let now = TimeVal::now();
        let mut writers = Vec::new();
        for (n, collect) in config.collects.iter().enumerate() {
            let mut header = format!(
                "protocol: 5\ndomain: {}\nstart-time: {}\nsender-id: {}\napp-name: {APP_NAME}\n",
                config.exp_id, now.sec, config.id
            );
            // liboml2 writes the metadata schema twice in the first file
            header.push_str(METADATA_SCHEMA);
            if n == 0 {
                header.push_str(METADATA_SCHEMA);
            }
            let mut streams = Vec::new();
            for s in &collect.streams {
                let mp = MPS.iter().position(|(name, _)| *name == s.mp).unwrap_or(0);
                header.push_str(&format!(
                    "schema: {} {APP_NAME}_{} {} \n",
                    mp + 1,
                    s.name,
                    MPS[mp].1
                ));
                streams.push(Stream { mp, seqno: 0 });
            }
            header.push_str("content: text\n\n");
            writers.push(Writer {
                path: collect.path.clone(),
                header,
                file: None,
                failed: false,
                streams,
            });
        }
        Ok(OmlOutputs {
            writers,
            start: now.as_secs_f64(),
            last_flush: monotonic_s(),
        })
    }

    /// A measure of measurement point `mp`, its values formatted
    pub fn inject(&mut self, mp: usize, values: &[String]) {
        let time = TimeVal::now().as_secs_f64() - self.start;
        for w in &mut self.writers {
            let mut lines = String::new();
            for s in w.streams.iter_mut().filter(|s| s.mp == mp) {
                s.seqno += 1;
                lines.push_str(&format!(
                    "{}\t{}\t{}\t{}\n",
                    fmt_f(time),
                    mp + 1,
                    s.seqno,
                    values.join("\t")
                ));
            }
            if !lines.is_empty() {
                w.write(&lines);
            }
        }
        let now = monotonic_s();
        if now - self.last_flush >= FLUSH_PERIOD_S {
            self.last_flush = now;
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        for w in &mut self.writers {
            if let Some(f) = &mut w.file {
                let _ = f.flush();
            }
        }
    }

    pub fn consumption(&mut self, sec: u32, usec: u32, p: f64, v: f64, c: f64) {
        self.inject(
            0,
            &[
                sec.to_string(),
                usec.to_string(),
                fmt_f(p),
                fmt_f(v),
                fmt_f(c),
            ],
        );
    }

    pub fn radio(&mut self, sec: u32, usec: u32, channel: u32, rssi: i32) {
        self.inject(
            1,
            &[
                sec.to_string(),
                usec.to_string(),
                channel.to_string(),
                rssi.to_string(),
            ],
        );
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
        self.inject(
            2,
            &[
                sec.to_string(),
                usec.to_string(),
                channel.to_string(),
                rssi.to_string(),
                lqi.to_string(),
                if crc_ok { "T" } else { "F" }.to_string(),
                length.to_string(),
            ],
        );
    }

    pub fn event(&mut self, sec: u32, usec: u32, value: u32, name: &str) {
        self.inject(
            3,
            &[
                sec.to_string(),
                usec.to_string(),
                value.to_string(),
                name.to_string(),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = "
<omlc id='m3_105' exp_id='4511'>
  <collect url='file:{dir}/consumption.oml' encoding='text'>
    <stream name=\"consumption\" mp=\"consumption\" samples='1' />
  </collect>
  <collect url='file:{dir}/radio.oml' encoding='text'>
    <stream name=\"radio\" mp=\"radio\" samples='1' />
  </collect>
  <collect url='file:{dir}/event.oml' encoding='text'>
    <stream name=\"event\" mp=\"event\" samples='1' />
  </collect>
  <collect url='file:{dir}/sniffer.oml' encoding='text'>
    <stream name=\"sniffer\" mp=\"sniffer\" samples='1' />
  </collect>
</omlc>
";

    #[test]
    fn config_and_files() {
        let dir = std::env::temp_dir().join(format!("cns-oml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = OmlConfig::parse(&XML.replace("{dir}", &dir.to_string_lossy())).unwrap();
        assert_eq!(config.id, "m3_105");
        assert_eq!(config.exp_id, "4511");
        assert_eq!(config.collects.len(), 4);
        assert_eq!(
            config.collects[3].streams[0],
            StreamConfig {
                name: "sniffer".into(),
                mp: "sniffer".into()
            }
        );

        let mut oml = OmlOutputs::start(&config).unwrap();
        oml.consumption(1797633824, 884538, 0.12116f32 as f64, 3.2725, f64::NAN);
        oml.consumption(1797633824, 885667, 0.1, 3.2, 0.03);
        oml.sniffer(1797633961, 780993, 26, -37, 255, true, 24);
        oml.event(5, 6, 1, "gpio1");
        oml.flush();

        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let cons = read("consumption.oml");
        let lines: Vec<&str> = cons.lines().collect();
        assert_eq!(lines[0], "protocol: 5");
        assert_eq!(lines[1], "domain: 4511");
        assert!(lines[2].starts_with("start-time: 17"));
        assert_eq!(lines[3], "sender-id: m3_105");
        assert_eq!(lines[4], "app-name: control_node_measures");
        assert_eq!(lines[5], lines[6]);
        assert_eq!(
            lines[7],
            "schema: 1 control_node_measures_consumption timestamp_s:uint32 timestamp_us:uint32 \
             power:double voltage:double current:double "
        );
        assert_eq!(lines[8], "content: text");
        assert_eq!(lines[9], "");
        let row: Vec<&str> = lines[10].split('\t').collect();
        assert_eq!(
            row[1..],
            [
                "1",
                "1",
                "1797633824",
                "884538",
                "0.121160",
                "3.272500",
                "nan"
            ]
        );
        assert!(lines[11].ends_with("\t1\t2\t1797633824\t885667\t0.100000\t3.200000\t0.030000"));

        let sniffer = read("sniffer.oml");
        assert_eq!(
            sniffer
                .lines()
                .filter(|l| l.starts_with("schema: 0"))
                .count(),
            1
        );
        assert!(sniffer.contains("schema: 3 control_node_measures_sniffer timestamp_s:uint32"));
        assert!(
            sniffer
                .lines()
                .last()
                .unwrap()
                .ends_with("\t3\t1\t1797633961\t780993\t26\t-37\t255\tT\t24")
        );
        assert!(
            read("event.oml")
                .lines()
                .last()
                .unwrap()
                .ends_with("\t4\t1\t5\t6\t1\tgpio1")
        );
        // no radio measure: no file
        assert!(!dir.join("radio.oml").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_errors() {
        assert!(OmlConfig::parse("<omlc id='a'><collect url='tcp:x:3003'/></omlc>").is_err());
        assert!(
            OmlConfig::parse("<omlc><collect url='file:/x'><stream mp='other'/></collect></omlc>")
                .is_err()
        );
        assert!(OmlConfig::parse("nothing").is_err());
        assert!(
            OmlConfig::parse("<omlc><collect url='file:/x' encoding='binary'/></omlc>").is_err()
        );
        // not closed
        assert!(OmlConfig::parse("<!-- <omlc id='a'>").is_err());
        assert!(OmlConfig::parse("<omlc id='a'").is_err());
        let commented = "<!-- <omlc id='a'> --><omlc id='b'></omlc>";
        assert_eq!(OmlConfig::parse(commented).unwrap().id, "b");
        // a value without its quotes is not one
        let config = OmlConfig::parse("<omlc id=node exp_id='7'></omlc>").unwrap();
        assert_eq!((config.id.as_str(), config.exp_id.as_str()), ("", "7"));
    }

    /// The files are read during the experiment
    #[test]
    fn written_each_second() {
        let dir = std::env::temp_dir().join(format!("cns-oml-flush-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let xml = XML.replace("{dir}", &dir.to_string_lossy());
        let mut oml = OmlOutputs::start(&OmlConfig::parse(&xml).unwrap()).unwrap();
        oml.radio(1, 0, 11, -91);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        oml.radio(2, 0, 11, -91);
        let radio = std::fs::read_to_string(dir.join("radio.oml")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(radio.matches("\t11\t-91\n").count(), 2);
    }

    #[test]
    fn file_that_cannot_be_written() {
        let dir = std::env::temp_dir().join(format!("cns-oml-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let xml = XML
            .replace("{dir}/consumption", "/nonexistent/consumption")
            .replace("{dir}", &dir.to_string_lossy());
        let mut oml = OmlOutputs::start(&OmlConfig::parse(&xml).unwrap()).unwrap();
        // the other files are written
        for usec in 0..3 {
            oml.consumption(1, usec, 0.1, 3.2, 0.03);
            oml.radio(1, usec, 11, -91);
        }
        oml.flush();
        let radio = std::fs::read_to_string(dir.join("radio.oml")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(radio.matches("\t11\t-91\n").count(), 3);
    }
}
