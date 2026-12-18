// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Frames read on the serial port: sync byte, length byte, payload

use crate::constants::SYNC_BYTE;

enum State {
    Idle,
    WaitLen,
    GetPayload,
}

/// Frame parser. The payload buffer is kept between frames as in the C
/// code: the decode error message prints its two first bytes, stale ones
/// for a frame shorter than 2.
pub struct FrameParser {
    state: State,
    data: [u8; 256],
    len: usize,
    idx: usize,
}

impl Default for FrameParser {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameParser {
    pub fn new() -> Self {
        FrameParser {
            state: State::Idle,
            data: [0; 256],
            len: 0,
            idx: 0,
        }
    }

    /// Parse received bytes, `handle` gets the payload buffer and the
    /// frame length for each complete frame
    pub fn parse(&mut self, rx: &[u8], handle: &mut dyn FnMut(&[u8; 256], usize)) {
        let mut cur = 0;
        while rx.len() > cur {
            match self.state {
                State::Idle => match rx[cur..].iter().position(|b| *b == SYNC_BYTE) {
                    Some(pos) => {
                        cur += pos + 1;
                        self.state = State::WaitLen;
                    }
                    None => return,
                },
                State::WaitLen => {
                    self.len = rx[cur] as usize;
                    self.idx = 0;
                    cur += 1;
                    self.state = State::GetPayload;
                }
                State::GetPayload => {
                    let n = (self.len - self.idx).min(rx.len() - cur);
                    self.data[self.idx..self.idx + n].copy_from_slice(&rx[cur..cur + n]);
                    self.idx += n;
                    cur += n;
                    if self.idx == self.len {
                        handle(&self.data, self.len);
                        self.state = State::Idle;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(parser: &mut FrameParser, rx: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        parser.parse(rx, &mut |data, len| out.push(data[..len].to_vec()));
        out
    }

    #[test]
    fn split_and_garbage() {
        let mut p = FrameParser::new();
        assert_eq!(
            frames(&mut p, &[0x01, 0x80, 0x02, 0xfa]),
            Vec::<Vec<u8>>::new()
        );
        assert_eq!(
            frames(&mut p, &[0x0a, 0x33, 0x80, 0x01, 0x11]),
            [vec![0xfa, 0x0a], vec![0x11]]
        );
        // a length byte equal to the sync byte is a length
        let mut rx = vec![0x80, 0x80];
        rx.extend([7u8; 0x80]);
        assert_eq!(frames(&mut p, &rx).len(), 1);
        // empty frame at the end of a read: handled with the next read
        assert!(frames(&mut p, &[0x80, 0x00]).is_empty());
        assert_eq!(frames(&mut p, &[0x55]), [Vec::<u8>::new()]);
    }
}
