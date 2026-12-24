// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! The subset of sscanf used by the command formats: `%<width>s`, `%i`,
//! white space (any amount, none included) and literal characters. Same
//! matching as the C library, so the commands accepted stay the same.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
}

impl Value {
    pub fn as_str(&self) -> &str {
        match self {
            Value::Str(s) => s,
            Value::Int(_) => "",
        }
    }

    /// As a C int: low 32 bits
    pub fn as_int(&self) -> i32 {
        match self {
            Value::Int(i) => *i as i32,
            Value::Str(_) => 0,
        }
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// strtol with base 0 at the start of `s`: (value, bytes used), None
/// without digits
pub fn strtol0(s: &[u8]) -> Option<(i64, usize)> {
    let mut i = 0;
    let mut negative = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        negative = s[i] == b'-';
        i += 1;
    }
    let (base, start) = if i + 1 < s.len()
        && s[i] == b'0'
        && (s[i + 1] == b'x' || s[i + 1] == b'X')
        && i + 2 < s.len()
        && s[i + 2].is_ascii_hexdigit()
    {
        (16, i + 2)
    } else if i < s.len() && s[i] == b'0' {
        (8, i)
    } else {
        (10, i)
    };
    let mut j = start;
    let mut value: i64 = 0;
    while j < s.len() {
        let digit = match (s[j] as char).to_digit(base) {
            Some(d) => d as i64,
            None => break,
        };
        value = value.saturating_mul(base as i64).saturating_add(digit);
        j += 1;
    }
    if j == start {
        return None;
    }
    Some((if negative { -value } else { value }, j))
}

/// Values converted from `input` with `fmt`, up to the first failure
pub fn sscanf(input: &str, fmt: &str) -> Vec<Value> {
    let s = input.as_bytes();
    let f = fmt.as_bytes();
    let mut values = Vec::new();
    let (mut i, mut k) = (0usize, 0usize);
    while k < f.len() {
        let c = f[k];
        if is_space(c) {
            while i < s.len() && is_space(s[i]) {
                i += 1;
            }
            k += 1;
            continue;
        }
        if c != b'%' {
            if i < s.len() && s[i] == c {
                i += 1;
                k += 1;
                continue;
            }
            return values;
        }
        k += 1;
        let mut width = 0usize;
        while k < f.len() && f[k].is_ascii_digit() {
            width = width * 10 + (f[k] - b'0') as usize;
            k += 1;
        }
        if k >= f.len() {
            return values;
        }
        let conv = f[k];
        k += 1;
        while i < s.len() && is_space(s[i]) {
            i += 1;
        }
        if i >= s.len() {
            return values;
        }
        match conv {
            b's' => {
                let max = if width == 0 { usize::MAX } else { width };
                let start = i;
                while i < s.len() && !is_space(s[i]) && i - start < max {
                    i += 1;
                }
                values.push(Value::Str(
                    String::from_utf8_lossy(&s[start..i]).into_owned(),
                ));
            }
            b'i' => match strtol0(&s[i..]) {
                Some((v, used)) => {
                    i += used;
                    values.push(Value::Int(v));
                }
                None => return values,
            },
            _ => return values,
        }
    }
    values
}

/// atoi: leading spaces, sign and decimal digits, 0 without digits
pub fn atoi(s: &str) -> i32 {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && is_space(b[i]) {
        i += 1;
    }
    let mut negative = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        negative = b[i] == b'-';
        i += 1;
    }
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v.saturating_mul(10).saturating_add((b[i] - b'0') as i64);
        i += 1;
    }
    (if negative { -v } else { v }) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[Value]) -> Vec<String> {
        v.iter()
            .map(|x| match x {
                Value::Str(s) => s.clone(),
                Value::Int(i) => i.to_string(),
            })
            .collect()
    }

    #[test]
    fn strings_and_widths() {
        assert_eq!(strs(&sscanf("start dc", "start %8s")), ["dc"]);
        assert_eq!(strs(&sscanf("start  dc extra", "start %8s")), ["dc"]);
        assert_eq!(strs(&sscanf("start abcdefghij", "start %8s")), ["abcdefgh"]);
        assert!(sscanf("start", "start %8s").is_empty());
        assert!(sscanf("stop dc", "start %8s").is_empty());
        // white space of the format matches none
        assert_eq!(strs(&sscanf("startx dc", "start %8s")), ["x"]);
    }

    #[test]
    fn integers() {
        let f = "config_consumption_measure %8s %8s p %i v %i c %i -p %8s -a %8s";
        let v = sscanf(
            "config_consumption_measure start 3.3V p 1 v 0 c 1 -p 140 -a 4",
            f,
        );
        assert_eq!(strs(&v), ["start", "3.3V", "1", "0", "1", "140", "4"]);
        assert_eq!(strs(&sscanf("x 0x1F", "x %i")), ["31"]);
        assert_eq!(strs(&sscanf("x 010", "x %i")), ["8"]);
        assert_eq!(strs(&sscanf("x -5", "x %i")), ["-5"]);
        assert_eq!(strs(&sscanf("x 09", "x %i %i")), ["0", "9"]);
        assert!(sscanf("x a", "x %i").is_empty());
        // white space before a value, none in the format
        assert_eq!(strs(&sscanf("x   5 dc", "x%i%8s")), ["5", "dc"]);
    }

    #[test]
    fn atoi_like_c() {
        assert_eq!(atoi("11"), 11);
        assert_eq!(atoi(" 26abc"), 26);
        assert_eq!(atoi("abc"), 0);
        assert_eq!(atoi("-3"), -3);
    }
}
