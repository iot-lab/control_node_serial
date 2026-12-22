// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! printf number formats of the C outputs: `%f` and `%.<p>g`

fn special(v: f64) -> Option<String> {
    if v.is_nan() {
        Some(if v.is_sign_negative() { "-nan" } else { "nan" }.to_string())
    } else if v.is_infinite() {
        Some(if v < 0.0 { "-inf" } else { "inf" }.to_string())
    } else {
        None
    }
}

/// printf `%f`
pub fn fmt_f(v: f64) -> String {
    special(v).unwrap_or_else(|| format!("{v:.6}"))
}

fn strip_zeros(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// printf `%.<precision>g`
pub fn fmt_g(v: f64, precision: usize) -> String {
    if let Some(s) = special(v) {
        return s;
    }
    let p = precision.max(1);
    if v == 0.0 {
        return if v.is_sign_negative() { "-0" } else { "0" }.to_string();
    }
    let e = format!("{:.*e}", p - 1, v);
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let x: i32 = exp.parse().unwrap_or(0);
    if x < -4 || x >= p as i32 {
        let sign = if x < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", strip_zeros(mantissa), sign, x.abs())
    } else {
        let decimals = (p as i32 - 1 - x) as usize;
        strip_zeros(&format!("{v:.decimals$}")).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g9_like_glibc() {
        assert_eq!(fmt_g(0.25, 9), "0.25");
        assert_eq!(fmt_g(3.25, 9), "3.25");
        assert_eq!(fmt_g(0.12116f32 as f64, 9), "0.121160001");
        assert_eq!(fmt_g(1e-5, 9), "1e-05");
        assert_eq!(fmt_g(123456789.0, 9), "123456789");
        assert_eq!(fmt_g(1234567890.0, 9), "1.23456789e+09");
        assert_eq!(fmt_g(0.0001, 9), "0.0001");
        assert_eq!(fmt_g(0.00001234, 9), "1.234e-05");
        assert_eq!(fmt_g(-2.5, 9), "-2.5");
        assert_eq!(fmt_g(0.0, 9), "0");
        assert_eq!(fmt_g(f64::NAN, 9), "nan");
        assert_eq!(fmt_g(99999999.95, 9), "100000000");
        assert_eq!(fmt_g(999999999.5, 9), "1e+09");
    }

    fn c_printf(fmt: &str, v: f64) -> String {
        let mut buf = [0u8; 64];
        let cfmt = std::ffi::CString::new(fmt).unwrap();
        // SAFETY: bounded output buffer, format with one double
        let n = unsafe {
            libc::snprintf(
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                cfmt.as_ptr(),
                v,
            )
        };
        String::from_utf8_lossy(&buf[..n as usize]).into_owned()
    }

    #[test]
    fn same_as_c_printf() {
        // float values as the control node sends, promoted to double
        let mut x: u32 = 0x1234_5678;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let v = f32::from_bits(x) as f64;
            if !v.is_finite() {
                continue;
            }
            assert_eq!(fmt_g(v, 9), c_printf("%.9g", v), "{v:e}");
            if v.abs() < 1e12 {
                assert_eq!(fmt_f(v), c_printf("%f", v), "{v:e}");
            }
        }
        for v in [
            0.0,
            -0.0,
            1.0,
            0.5,
            1e-4,
            9.9999999e-5,
            123456789.0,
            1e9,
            0.000123456789,
        ] {
            assert_eq!(fmt_g(v, 9), c_printf("%.9g", v));
            assert_eq!(fmt_f(v), c_printf("%f", v));
        }
    }

    #[test]
    fn f_like_glibc() {
        assert_eq!(fmt_f(0.121160), "0.121160");
        assert_eq!(fmt_f(3.2725), "3.272500");
        assert_eq!(fmt_f(f64::NAN), "nan");
        assert_eq!(fmt_f(f64::NEG_INFINITY), "-inf");
        assert_eq!(fmt_f(f64::INFINITY), "inf");
        assert_eq!(fmt_f(-0.0000004), "-0.000000");
    }
}
