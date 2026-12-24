// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Commands read on stdin, translated into control node frames, and the
//! answers of the control node printed for the gateway

use std::sync::{Arc, Mutex};

use crate::constants::*;
use crate::scanf::{Value, atoi, sscanf};
use crate::time::TimeVal;

/// Time sent by the last set_time, None once acknowledged
pub type SetTimeRef = Arc<Mutex<Option<TimeVal>>>;

const ALIM: [(&str, u8); 3] = [
    ("dc", DC_NO_CHARGE),
    ("dc_charge", DC_CHARGE),
    ("battery", BATTERY),
];
const ARCHI: [(&str, u8); 2] = [("m3", 3), ("a8", 8)];
const POWER_SOURCES: [(&str, u8); 3] = [
    ("3.3V", PW_SRC_3_3V),
    ("5V", PW_SRC_5V),
    ("BATT", PW_SRC_BATT),
];
const STATES: [(&str, u8); 2] = [("start", START), ("stop", STOP)];
const GPIOS: [(&str, u8); 3] = [
    ("pps", GPIO_EVENT_PPS),
    ("gpio1", GPIO_EVENT_GPIO1),
    ("gpio2", GPIO_EVENT_GPIO2),
];
pub const ACKS: [(&str, u8); 2] = [("ACK", ACK), ("NACK", NACK)];

/// Frame type of each command name, in the order of the C table
pub const COMMAND_TYPES: [(&str, u8); 17] = [
    ("error", LOGGER_FRAME),
    ("start", OPEN_NODE_START),
    ("stop", OPEN_NODE_STOP),
    ("set_time", SET_TIME),
    ("set_node_id", SET_NODE_ID),
    ("green_led_on", GREEN_LED_ON),
    ("green_led_blink", GREEN_LED_BLINK),
    ("config_radio_stop", CONFIG_RADIO_STOP),
    ("config_radio_measure", CONFIG_RADIO_MEAS),
    ("config_radio_sniffer", CONFIG_RADIO_SNIFFER),
    ("config_consumption_measure", CONFIG_CONSUMPTION),
    ("config_gpio", CONFIG_GPIO),
    ("test_radio_ping_pong", TEST_RADIO_PING_PONG),
    ("test_gpio", TEST_GPIO),
    ("test_i2c", TEST_I2C2),
    ("test_pps", TEST_PPS),
    ("test_got_pps", TEST_GOT_PPS),
];

pub fn get_val(key: &str, dict: &[(&str, u8)]) -> Option<u8> {
    dict.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

pub fn get_key(val: u8, dict: &[(&'static str, u8)]) -> Option<&'static str> {
    dict.iter().find(|(_, v)| *v == val).map(|(k, _)| *k)
}

#[derive(Clone, Copy)]
enum Handler {
    NoArgs,
    SetTime,
    SetNodeId,
    Alim,
    StartStop,
    Consumption,
    RadioMeasure,
    RadioSniffer,
    Gpio,
    RadioPingPong,
}

/// Command formats, in the order they are tried, and their conversions
const FORMATS: [(&str, usize, Handler); 19] = [
    ("start %8s", 1, Handler::Alim),
    ("stop %8s", 1, Handler::Alim),
    (
        "config_consumption_measure %8s %8s p %i v %i c %i -p %8s -a %8s",
        7,
        Handler::Consumption,
    ),
    ("config_consumption_measure %8s", 1, Handler::Consumption),
    ("config_radio_measure %256s %i %i", 3, Handler::RadioMeasure),
    ("config_radio_sniffer %256s %i", 2, Handler::RadioSniffer),
    ("config_radio_stop", 0, Handler::NoArgs),
    ("config_gpio %8s %64s", 2, Handler::Gpio),
    ("config_gpio %8s", 1, Handler::Gpio),
    ("set_time", 0, Handler::SetTime),
    ("set_node_id %8s %i", 2, Handler::SetNodeId),
    ("green_led_on", 0, Handler::NoArgs),
    ("green_led_blink", 0, Handler::NoArgs),
    ("test_gpio %8s", 1, Handler::StartStop),
    ("test_i2c %8s", 1, Handler::StartStop),
    ("test_pps %8s", 1, Handler::StartStop),
    ("test_got_pps", 0, Handler::NoArgs),
    ("test_radio_ping_pong %8s %i %8s", 3, Handler::RadioPingPong),
    ("test_radio_ping_pong %8s", 1, Handler::RadioPingPong),
];

fn arg(values: &[Value], i: usize) -> &str {
    values.get(i).map(Value::as_str).unwrap_or("")
}

fn int_arg(values: &[Value], i: usize) -> i32 {
    values.get(i).map(Value::as_int).unwrap_or(0)
}

/// "11,12" -> bits 11 and 12, channels out of 11..26 ignored
fn channels_flag(list: &str) -> u32 {
    list.split(',')
        .filter(|s| !s.is_empty())
        .map(atoi)
        .filter(|c| (11..=26).contains(c))
        .fold(0, |flag, c| flag | 1 << c)
}

/// "pps,gpio1" -> mask, None if empty or unknown
fn gpios_flag(list: &str) -> Option<u8> {
    let mut flag = 0;
    for name in list.split(',').filter(|s| !s.is_empty()) {
        flag |= get_val(name, &GPIOS)?;
    }
    (flag != 0).then_some(flag)
}

/// Payload of a command after its type byte, None if invalid
fn payload(handler: Handler, v: &[Value], set_time: &SetTimeRef) -> Option<Vec<u8>> {
    let mut p = Vec::new();
    match handler {
        Handler::NoArgs => {}
        Handler::SetTime => {
            let now = TimeVal::now();
            *set_time.lock().unwrap() = Some(now);
            p.extend((now.sec as u32).to_le_bytes());
            p.extend((now.usec as u32).to_le_bytes());
        }
        Handler::SetNodeId => {
            let archi = get_val(arg(v, 0), &ARCHI);
            let num = int_arg(v, 1) as u16;
            let id = (0xf000 & ((archi.unwrap_or(0xff) as u16) << 12)) | (0x0fff & num);
            p.extend(id.to_le_bytes());
            archi?;
        }
        Handler::Alim => p.push(get_val(arg(v, 0), &ALIM)?),
        Handler::StartStop => p.push(get_val(arg(v, 0), &STATES)?),
        Handler::Consumption => {
            let state = get_val(arg(v, 0), &STATES)?;
            p.push(state);
            if state == START {
                let src = get_val(arg(v, 1), &POWER_SOURCES)?;
                let mut config_0 = src;
                if int_arg(v, 2) != 0 {
                    config_0 |= MEASURE_POWER;
                }
                if int_arg(v, 3) != 0 {
                    config_0 |= MEASURE_VOLTAGE;
                }
                if int_arg(v, 4) != 0 {
                    config_0 |= MEASURE_CURRENT;
                }
                let period = get_val(arg(v, 5), &PERIODS)?;
                let average = get_val(arg(v, 6), &AVERAGES)?;
                p.extend([config_0, period | average]);
            } else {
                p.extend([0, 0]);
            }
        }
        Handler::RadioMeasure => {
            let flag = channels_flag(arg(v, 0));
            let period = int_arg(v, 1) as u32;
            let num = int_arg(v, 2) as u32;
            if flag == 0 || period & 0xffff == 0 || num > 0xff {
                return None;
            }
            p.extend(flag.to_le_bytes());
            p.extend((period as u16).to_le_bytes());
            p.push(num as u8);
        }
        Handler::RadioSniffer => {
            let flag = channels_flag(arg(v, 0));
            let period = int_arg(v, 1) as u32;
            let several = flag & flag.wrapping_sub(1) != 0;
            if flag == 0 || (several && period & 0xffff == 0) || (!several && period != 0) {
                return None;
            }
            p.extend(flag.to_le_bytes());
            p.extend((period as u16).to_le_bytes());
        }
        Handler::Gpio => {
            let state = get_val(arg(v, 0), &STATES)?;
            p.push(state);
            if state == START {
                p.push(gpios_flag(arg(v, 1))?);
            } else {
                if !arg(v, 1).is_empty() {
                    return None;
                }
                p.push(0);
            }
        }
        Handler::RadioPingPong => {
            let state = get_val(arg(v, 0), &STATES)?;
            p.push(state);
            if state == START {
                let channel = int_arg(v, 1) as u32;
                if !(11..=26).contains(&channel) {
                    return None;
                }
                p.push(channel as u8);
                p.push(get_val(arg(v, 2), &RADIO_POWERS)?);
            } else {
                p.extend([0, 0]);
            }
        }
    }
    Some(p)
}

/// Frame of a command line (without its new line): sync byte, length,
/// payload. None for an invalid command.
pub fn parse_cmd(line: &str, set_time: &SetTimeRef) -> Option<Vec<u8>> {
    let (fmt, handler) = FORMATS.iter().find_map(|(fmt, count, handler)| {
        let matched = if *count == 0 {
            line == *fmt
        } else {
            sscanf(line, fmt).len() == *count
        };
        matched.then_some((*fmt, *handler))
    })?;
    // first token up to a space, at most 32 bytes
    let token = line.split(' ').next().unwrap_or("");
    if token.len() > 32 {
        return None;
    }
    let cmd_type = get_val(token, &COMMAND_TYPES)?;
    let values = sscanf(line, fmt);
    let payload = payload(handler, &values, set_time)?;
    let mut frame = vec![SYNC_BYTE, (payload.len() + 1) as u8, cmd_type];
    frame.extend(payload);
    Some(frame)
}

/// Message for a command answer frame (type, ACK/NACK or error code), Err
/// with the C return code for a frame that is not an answer
pub fn answer_message(data: &[u8]) -> Result<String, i32> {
    if data.len() != 2 {
        return Err(-1);
    }
    let cmd = get_key(data[0], &COMMAND_TYPES);
    if data[0] == LOGGER_FRAME {
        return Ok(format!("error {}\n", data[1] as i8));
    }
    match (cmd, get_key(data[1], &ACKS)) {
        (Some(cmd), Some(ack)) => Ok(format!("{cmd} {ack}\n")),
        _ => Err(-3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(line: &str) -> Option<Vec<u8>> {
        parse_cmd(line, &Arc::new(Mutex::new(None)))
    }

    fn payload_of(line: &str) -> Vec<u8> {
        let f = frame(line).unwrap_or_else(|| panic!("invalid: {line}"));
        assert_eq!(f[0], SYNC_BYTE);
        assert_eq!(f[1] as usize, f.len() - 2);
        f[2..].to_vec()
    }

    #[test]
    fn simple_commands() {
        let set_time = Arc::new(Mutex::new(None));
        let p = parse_cmd("set_time", &set_time).unwrap();
        assert_eq!(p.len(), 2 + 9);
        assert_eq!(p[2], SET_TIME);
        let sec = u32::from_le_bytes(p[3..7].try_into().unwrap()) as i64;
        assert!((sec - TimeVal::now().sec).abs() <= 2);
        assert!(set_time.lock().unwrap().is_some());
        assert_eq!(payload_of("set_node_id m3 1"), [SET_NODE_ID, 0x01, 0x30]);
        assert_eq!(payload_of("set_node_id a8 266"), [SET_NODE_ID, 0x0A, 0x81]);
        assert_eq!(payload_of("start dc"), [OPEN_NODE_START, DC_NO_CHARGE]);
        assert_eq!(payload_of("stop battery"), [OPEN_NODE_STOP, BATTERY]);
        assert_eq!(payload_of("green_led_on"), [GREEN_LED_ON]);
        assert_eq!(payload_of("green_led_blink"), [GREEN_LED_BLINK]);
        assert!(frame("start nothing").is_none());
        assert!(frame("green_led_on ").is_none());
        assert!(frame("unknown").is_none());
        // the format matches it, up to 8 characters
        assert!(frame(&format!("start{}", "x".repeat(40))).is_none());
    }

    #[test]
    fn consumption() {
        assert_eq!(
            payload_of("config_consumption_measure stop"),
            [CONFIG_CONSUMPTION, STOP, 0, 0]
        );
        assert_eq!(
            payload_of("config_consumption_measure start 3.3V p 1 v 1 c 1 -p 140 -a 1"),
            [CONFIG_CONSUMPTION, START, PW_SRC_3_3V | 7, 0]
        );
        assert_eq!(
            payload_of("config_consumption_measure start BATT p 0 v 1 c 0 -p 8244 -a 1024"),
            [
                CONFIG_CONSUMPTION,
                START,
                PW_SRC_BATT | MEASURE_VOLTAGE,
                7 | 7 << 4
            ]
        );
        for bad in [
            "config_consumption_measure",
            "config_consumption_measure start invalid_args",
            "config_consumption_measure inval_cmd",
            "config_consumption_measure inval 3.3V p 1 v 1 c 1 -p 8244 -a 1024",
            "config_consumption_measure start 3.3V p 1 v 1 c 1 -p 141 -a 1",
        ] {
            assert!(frame(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn radio() {
        assert_eq!(payload_of("config_radio_stop"), [CONFIG_RADIO_STOP]);
        assert_eq!(
            payload_of("config_radio_measure 11 100 0"),
            [CONFIG_RADIO_MEAS, 0, 1 << 3, 0, 0, 100, 0, 0]
        );
        assert_eq!(
            payload_of("config_radio_measure 16,17,18 256 10"),
            [CONFIG_RADIO_MEAS, 0, 0, 7, 0, 0, 1, 10]
        );
        for bad in [
            "config_radio_measure invalid",
            "config_radio_measure 15 0 1",
            "config_radio_measure 15 65536 1",
            "config_radio_measure 15 1 256",
            "config_radio_measure 10,27 1 1",
        ] {
            assert!(frame(bad).is_none(), "{bad}");
        }
        assert_eq!(
            payload_of("config_radio_sniffer 11 0"),
            [CONFIG_RADIO_SNIFFER, 0, 8, 0, 0, 0, 0]
        );
        assert_eq!(
            payload_of("config_radio_sniffer 11,12 100"),
            [CONFIG_RADIO_SNIFFER, 0, 0x18, 0, 0, 100, 0]
        );
        assert!(frame("config_radio_sniffer 11 100").is_none());
        assert!(frame("config_radio_sniffer 11,12 0").is_none());
        assert_eq!(
            payload_of("test_radio_ping_pong start 11 3dBm"),
            [TEST_RADIO_PING_PONG, START, 11, 38]
        );
        assert_eq!(
            payload_of("test_radio_ping_pong stop"),
            [TEST_RADIO_PING_PONG, STOP, 0, 0]
        );
        assert!(frame("test_radio_ping_pong start 10 3dBm").is_none());
        assert!(frame("test_radio_ping_pong start 11 4dBm").is_none());
    }

    #[test]
    fn gpio_and_tests() {
        assert_eq!(
            payload_of("config_gpio start pps,gpio2"),
            [CONFIG_GPIO, START, 0b101]
        );
        assert_eq!(payload_of("config_gpio stop"), [CONFIG_GPIO, STOP, 0]);
        assert!(frame("config_gpio start").is_none());
        assert!(frame("config_gpio start gpio3").is_none());
        assert!(frame("config_gpio stop gpio1").is_none());
        assert_eq!(payload_of("test_gpio start"), [TEST_GPIO, START]);
        assert_eq!(payload_of("test_i2c stop"), [TEST_I2C2, STOP]);
        assert_eq!(payload_of("test_pps start"), [TEST_PPS, START]);
        assert_eq!(payload_of("test_got_pps"), [TEST_GOT_PPS]);
    }

    #[test]
    fn answers() {
        assert_eq!(
            answer_message(&[OPEN_NODE_START, ACK]).unwrap(),
            "start ACK\n"
        );
        assert_eq!(
            answer_message(&[CONFIG_GPIO, NACK]).unwrap(),
            "config_gpio NACK\n"
        );
        assert_eq!(answer_message(&[LOGGER_FRAME, 0xfe]).unwrap(), "error -2\n");
        assert_eq!(answer_message(&[0x42, ACK]), Err(-3));
        assert_eq!(answer_message(&[OPEN_NODE_START, 0x5]), Err(-3));
        assert_eq!(answer_message(&[OPEN_NODE_START]), Err(-1));
    }
}
