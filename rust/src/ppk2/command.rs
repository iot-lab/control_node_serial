// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Commands of the gateway on stdin, the protocol of control_node_serial
//! (gateway_code/control_nodes/cn_iotlab/cn_protocol.py). Each command is
//! answered on stderr with `<command> ACK` or `<command> NACK`.

/// Sample period of the PPK2, in us
pub const SAMPLE_PERIOD_US: u32 = 10;
/// Logic inputs D0 to D6 for the events, D7 is the pulse of the gateway
pub const EVENT_LINES: u8 = 7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsumptionConfig {
    pub power: bool,
    pub voltage: bool,
    pub current: bool,
    /// Samples averaged into one measure
    pub samples: u32,
    /// Min and max of the samples of a measure sent with it (several
    /// samples a measure only)
    pub minmax: bool,
    /// Samples after a change of range smoothed, else the raw ones
    pub smooth: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// DUT power on (`start dc`) or off (`stop dc`)
    Power(bool),
    /// Measures stopped (None) or started
    Consumption(Option<ConsumptionConfig>),
    /// Logic inputs with events, bit n for Dn
    Gpio(u8),
    /// Commands of the M3 control node without effect here (set_time,
    /// set_node_id, leds, radio stop)
    Nop,
}

/// Parse a command line; Err is the name of the command to NACK
pub fn parse(line: &str) -> Result<Command, String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let name = words.first().copied().unwrap_or("").to_string();
    let nack = || name.clone();
    match words.as_slice() {
        ["start", "dc"] => Ok(Command::Power(true)),
        ["stop", "dc"] => Ok(Command::Power(false)),
        ["set_time"]
        | ["set_node_id", ..]
        | ["green_led_blink"]
        | ["green_led_on"]
        | ["config_radio_stop"] => Ok(Command::Nop),
        ["config_consumption_measure", "stop"] => Ok(Command::Consumption(None)),
        ["config_consumption_measure", "start", _source, rest @ ..] => parse_consumption(rest)
            .map(|c| Command::Consumption(Some(c)))
            .ok_or_else(nack),
        ["config_gpio", "stop"] => Ok(Command::Gpio(0)),
        ["config_gpio", "start", names] => parse_gpios(names).map(Command::Gpio).ok_or_else(nack),
        _ => Err(nack()),
    }
}

/// `p <0|1> v <0|1> c <0|1> -p <period us> -a <average> [-m <0|1>] [-s <0|1>]`
///
/// The measure lasts period x average, as on the M3, made of
/// period x average / 10 us samples of the PPK2. `-m` sends the min and
/// max of these samples with each measure, `-s` smooths the ones after a
/// change of range (`RangeSmoother`), raw without it; both on by default.
fn parse_consumption(words: &[&str]) -> Option<ConsumptionConfig> {
    let flag = |s: &str| match s {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    };
    let (mut minmax, mut smooth) = (true, true);
    let mut words = words;
    while let [head @ .., option @ ("-m" | "-s"), value] = words {
        let value = flag(value)?;
        if *option == "-m" {
            minmax = value;
        } else {
            smooth = value;
        }
        words = head;
    }
    let [
        p_key,
        p,
        v_key,
        v,
        c_key,
        c,
        period_key,
        period,
        average_key,
        average,
    ] = words
    else {
        return None;
    };
    if (*p_key, *v_key, *c_key, *period_key, *average_key) != ("p", "v", "c", "-p", "-a") {
        return None;
    }
    let period: u32 = period.parse().ok()?;
    let average: u32 = average.parse().ok()?;
    let samples = (period.checked_mul(average)? / SAMPLE_PERIOD_US).max(1);
    Some(ConsumptionConfig {
        power: flag(p)?,
        voltage: flag(v)?,
        current: flag(c)?,
        samples,
        minmax,
        smooth,
    })
}

/// `gpio0,gpio3`: lines D0 to D6
fn parse_gpios(names: &str) -> Option<u8> {
    let mut mask = 0u8;
    for name in names.split(',') {
        let line: u8 = name.strip_prefix("gpio")?.parse().ok()?;
        if line >= EVENT_LINES {
            return None;
        }
        mask |= 1 << line;
    }
    Some(mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power() {
        assert_eq!(parse("start dc"), Ok(Command::Power(true)));
        assert_eq!(parse("stop dc"), Ok(Command::Power(false)));
        assert_eq!(parse("start battery"), Err("start".into()));
    }

    #[test]
    fn consumption() {
        assert_eq!(
            parse("config_consumption_measure start 3.3V p 1 v 0 c 1 -p 1100 -a 4"),
            Ok(Command::Consumption(Some(ConsumptionConfig {
                power: true,
                voltage: false,
                current: true,
                samples: 440,
                minmax: true,
                smooth: true,
            })))
        );
        match parse("config_consumption_measure start 3.3V p 0 v 0 c 1 -p 100 -a 1 -m 0") {
            Ok(Command::Consumption(Some(c))) => {
                assert!(!c.minmax && c.smooth && c.samples == 10);
            }
            other => panic!("{other:?}"),
        }
        for (options, minmax) in [("-s 0", true), ("-m 0 -s 0", false), ("-s 0 -m 0", false)] {
            let start = "config_consumption_measure start 3.3V p 0 v 0 c 1 -p 100 -a 1";
            match parse(&format!("{start} {options}")) {
                Ok(Command::Consumption(Some(c))) => {
                    assert!(!c.smooth && c.minmax == minmax, "{options}");
                }
                other => panic!("{options}: {other:?}"),
            }
        }
        assert!(
            parse("config_consumption_measure start 3.3V p 0 v 0 c 1 -p 100 -a 1 -m 2").is_err()
        );
        assert!(parse("config_consumption_measure start 3.3V p 0 v 0 c 1 -p 100 -a 1 -m").is_err());
        assert_eq!(
            parse("config_consumption_measure stop"),
            Ok(Command::Consumption(None))
        );
        assert!(parse("config_consumption_measure start 3.3V p 1").is_err());
        // the values in an other order
        assert!(parse("config_consumption_measure start 3.3V c 1 v 0 p 0 -p 100 -a 1").is_err());
    }

    fn samples(line: &str) -> u32 {
        match parse(line) {
            Ok(Command::Consumption(Some(config))) => config.samples,
            other => panic!("not a consumption start: {other:?}"),
        }
    }

    #[test]
    fn consumption_sample_counts() {
        let cmd = |period: u32, average: u32| {
            format!("config_consumption_measure start 3.3V p 1 v 1 c 1 -p {period} -a {average}")
        };
        assert_eq!(samples(&cmd(10, 1)), 1);
        assert_eq!(samples(&cmd(20, 1)), 2);
        assert_eq!(samples(&cmd(100_000, 1)), 10_000);
        // the largest measure, 10.24 M samples, no overflow
        assert_eq!(samples(&cmd(100_000, 1024)), 10_240_000);
    }

    #[test]
    fn gpio() {
        assert_eq!(
            parse("config_gpio start gpio0,gpio6"),
            Ok(Command::Gpio(0x41))
        );
        assert_eq!(parse("config_gpio stop"), Ok(Command::Gpio(0)));
        assert_eq!(parse("config_gpio start gpio7"), Err("config_gpio".into()));
    }

    #[test]
    fn others() {
        assert_eq!(parse("set_time"), Ok(Command::Nop));
        assert_eq!(parse("set_node_id m3 1"), Ok(Command::Nop));
        assert_eq!(parse("config_radio_stop"), Ok(Command::Nop));
        assert_eq!(
            parse("config_radio_measure 11 1 1"),
            Err("config_radio_measure".into())
        );
    }
}
