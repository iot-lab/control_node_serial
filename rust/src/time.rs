// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Wall clock and monotonic time, as gettimeofday and clock_gettime

use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TimeVal {
    pub sec: i64,
    pub usec: i64,
}

impl TimeVal {
    pub fn now() -> Self {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        TimeVal {
            sec: d.as_secs() as i64,
            usec: d.subsec_micros() as i64,
        }
    }

    pub fn as_secs_f64(&self) -> f64 {
        self.sec as f64 + self.usec as f64 / 1e6
    }

    /// x - y as timeval_substract of the C code (GNU libc manual)
    pub fn subtract(x: TimeVal, mut y: TimeVal) -> TimeVal {
        if x.usec < y.usec {
            let nsec = (y.usec - x.usec) / 1_000_000 + 1;
            y.usec -= 1_000_000 * nsec;
            y.sec += nsec;
        }
        if x.usec - y.usec > 1_000_000 {
            let nsec = (x.usec - y.usec) / 1_000_000;
            y.usec += 1_000_000 * nsec;
            y.sec -= nsec;
        }
        TimeVal {
            sec: x.sec - y.sec,
            usec: x.usec - y.usec,
        }
    }
}

/// Whole seconds of CLOCK_MONOTONIC
pub fn monotonic_s() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointer to a timespec
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    // time_t is 32 bit on some targets (musl armhf)
    #[allow(clippy::useless_conversion)]
    i64::from(ts.tv_sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtract() {
        let r = TimeVal::subtract(
            TimeVal { sec: 10, usec: 100 },
            TimeVal {
                sec: 8,
                usec: 900_000,
            },
        );
        assert_eq!(
            r,
            TimeVal {
                sec: 1,
                usec: 100_100
            }
        );
        let r = TimeVal::subtract(
            TimeVal { sec: 10, usec: 500 },
            TimeVal { sec: 10, usec: 400 },
        );
        assert_eq!(r, TimeVal { sec: 0, usec: 100 });
        // more than a second in the us
        let late = TimeVal {
            sec: 10,
            usec: 2_500_100,
        };
        let r = TimeVal::subtract(late, TimeVal { sec: 8, usec: 100 });
        assert_eq!(
            r,
            TimeVal {
                sec: 4,
                usec: 500_000
            }
        );
    }
}
