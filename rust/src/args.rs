// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Command line, as getopt "dt:c:j:s:p:" of the C code

use std::net::Ipv4Addr;

use crate::outputs::json::stream_from_name;
use crate::print_error;

pub const TTY_PATH: &str = "/dev/ttyCN";
pub const EINVAL: i32 = 22;

/// The control node driven by the program
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// The IoT-LAB control node of the M3 and A8 nodes, on its serial port
    Iotlab,
    /// A Nordic Power Profiler Kit II
    Ppk2,
}

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub print_measures: bool,
    pub tty_path: String,
    pub oml_config: Option<String>,
    pub json_paths: [Option<String>; 4],
    pub socket_addr: Option<String>,
    pub stream_period_ms: u32,
    pub collector: Option<String>,
    pub node: Option<String>,
    pub source: Option<Ipv4Addr>,
}

pub fn usage(program: &str) {
    print_error(&format!(
        "Usage: {program} [--backend iotlab|ppk2] [-d] [-t tty_path] [-c oml_config_file] [-j stream=path]... [-s host:port [-p period_ms]] [-m host:port [-n node] [-b address]]\n"
    ));
    print_error("  backend: Control node, first argument. iotlab (default), its options below;\n");
    print_error("     ppk2, a Nordic PPK2, its options printed when no tty is given.\n");
    print_error("  d: debug mode, print measures\n");
    print_error(&format!("  t: Set tty path. Default {TTY_PATH}\n"));
    print_error("  c: OML config file path.\n");
    print_error(
        "  j: JSON lines file of a stream (consumption, radio, event, sniffer), repeatable.\n",
    );
    print_error("  s: Streaming socket address, JSON lines.\n");
    print_error("  p: Streamed consumption downsampling period (ms).\n");
    print_error("  m: Measures collector address.\n");
    print_error("  n: Node name sent to the collector. Default the host name.\n");
    print_error("     Session token in the environment variable IOTLAB_COLLECTOR_TOKEN.\n");
    print_error("  b: IPv4 address the collector connections come from.\n");
}

/// strtol base 10 of the whole string, as checked by the C code
fn parse_period(s: &str) -> Option<i64> {
    let t = s.trim_start();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if s.is_empty() || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i64 = digits.parse().unwrap_or(i64::MAX);
    Some(if t.starts_with('-') { -v } else { v })
}

/// The backend of `--backend <iotlab|ppk2>`, the first argument, and the
/// arguments left: its options. The IoT-LAB control node without it, as the C
/// tool. Err with the exit code after the error message and the usage
pub fn split_backend<'a>(
    program: &str,
    args: &'a [String],
) -> Result<(Backend, &'a [String]), i32> {
    let message = match args {
        [option, name, options @ ..] if option == "--backend" => match name.as_str() {
            "iotlab" => return Ok((Backend::Iotlab, options)),
            "ppk2" => return Ok((Backend::Ppk2, options)),
            _ => format!("Unknown backend '{name}'\n"),
        },
        [option] if option == "--backend" => "Option --backend requires an argument.\n".into(),
        _ => return Ok((Backend::Iotlab, args)),
    };
    print_error(&message);
    usage(program);
    Err(EINVAL)
}

/// Options of the IoT-LAB control node; Err with the exit code after the
/// error messages and the usage
pub fn parse(program: &str, args: &[String]) -> Result<Args, i32> {
    let mut a = Args {
        tty_path: TTY_PATH.to_string(),
        ..Default::default()
    };
    let fail = |msg: String| {
        if !msg.is_empty() {
            print_error(&msg);
        }
        usage(program);
        Err(EINVAL)
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            continue;
        }
        let opts = &arg[1..];
        for (k, opt) in opts.char_indices() {
            if opt == 'd' {
                a.print_measures = true;
                continue;
            }
            if !"tcjspmnb".contains(opt) {
                if opt.is_ascii_graphic() || opt == ' ' {
                    return fail(format!("Unknown option `-{opt}`.\n"));
                }
                return fail(format!("Unknown option character`\\x{:x}`.\n", opt as u32));
            }
            let rest = &opts[k + opt.len_utf8()..];
            let value = if !rest.is_empty() {
                rest.to_string()
            } else if i < args.len() {
                i += 1;
                args[i - 1].clone()
            } else {
                return fail(format!("Option -{opt} requires an argument.\n"));
            };
            match opt {
                't' => a.tty_path = value,
                'c' => a.oml_config = Some(value),
                's' => a.socket_addr = Some(value),
                'm' => a.collector = Some(value),
                'n' => a.node = Some(value),
                'b' => match value.parse() {
                    Ok(source) => a.source = Some(source),
                    Err(_) => return fail(format!("Invalid address '{value}'\n")),
                },
                'j' => match value.split_once('=') {
                    Some((name, path)) if !path.is_empty() => match stream_from_name(name) {
                        Some(s) => a.json_paths[s] = Some(path.to_string()),
                        None => return fail(format!("Unknown stream '{name}'\n")),
                    },
                    _ => {
                        return fail(format!(
                            "Invalid JSON output '{value}', expected stream=path\n"
                        ));
                    }
                },
                _ => match parse_period(&value) {
                    Some(p) if p > 0 && p <= 3_600_000 => a.stream_period_ms = p as u32,
                    _ => return fail(format!("Invalid period '{value}'\n")),
                },
            }
            break;
        }
    }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Args, i32> {
        parse(
            "cns",
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn options() {
        let a = p(&[
            "-d",
            "-t",
            "/dev/x",
            "-c",
            "oml.xml",
            "-jconsumption=c.jsonl",
            "-j",
            "event=e.jsonl",
            "-s",
            "localhost:24224",
            "-p",
            "100",
        ])
        .unwrap();
        assert!(a.print_measures);
        assert_eq!(a.tty_path, "/dev/x");
        assert_eq!(a.oml_config.as_deref(), Some("oml.xml"));
        assert_eq!(a.json_paths[0].as_deref(), Some("c.jsonl"));
        assert_eq!(a.json_paths[2].as_deref(), Some("e.jsonl"));
        assert_eq!(a.socket_addr.as_deref(), Some("localhost:24224"));
        assert_eq!(a.stream_period_ms, 100);
        assert_eq!(p(&["-dt", "/dev/y"]).unwrap().tty_path, "/dev/y");
        assert_eq!(p(&[]).unwrap().tty_path, TTY_PATH);
        // as getopt: words that are not options skipped, the end of them
        assert!(p(&["word", "-", "-d"]).unwrap().print_measures);
        assert!(!p(&["--", "-d"]).unwrap().print_measures);
        let a = p(&["-m", "site:30100", "-nm3-1"]).unwrap();
        assert_eq!(a.collector.as_deref(), Some("site:30100"));
        assert_eq!(a.node.as_deref(), Some("m3-1"));
        assert_eq!(a.source, None);
        let a = p(&["-b", "172.16.6.3"]).unwrap();
        assert_eq!(a.source, Some(Ipv4Addr::new(172, 16, 6, 3)));
    }

    #[test]
    fn backend_before_its_options() {
        let strings = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let split = |args: &[&str]| {
            split_backend("cns", &strings(args)).map(|(backend, left)| (backend, left.to_vec()))
        };
        // the IoT-LAB control node without it, as the C tool
        let iotlab = Ok((Backend::Iotlab, strings(&["-t", "/dev/x"])));
        assert_eq!(split(&["-t", "/dev/x"]), iotlab);
        assert_eq!(split(&["--backend", "iotlab", "-t", "/dev/x"]), iotlab);
        assert_eq!(split(&[]), Ok((Backend::Iotlab, vec![])));
        assert_eq!(
            split(&["--backend", "ppk2", "-t", "/dev/x", "--pps"]),
            Ok((Backend::Ppk2, strings(&["-t", "/dev/x", "--pps"])))
        );
        assert_eq!(split(&["--backend", "ppk3"]), Err(EINVAL));
        assert_eq!(split(&["--backend"]), Err(EINVAL));
        // not among the options of a backend
        assert_eq!(p(&["-d", "--backend", "ppk2"]), Err(EINVAL));
    }

    #[test]
    fn errors() {
        for bad in [
            &["-x"][..],
            &["-\t"],
            &["-t"],
            &["-m"],
            &["-b", "m3-1"],
            &["-j", "other=x"],
            &["-j", "radio="],
            &["-j", "radio"],
            &["-p", "0"],
            &["-p", "3600001"],
            &["-p", "1x"],
            &["-p", ""],
        ] {
            assert_eq!(p(bad), Err(EINVAL), "{bad:?}");
        }
    }
}
