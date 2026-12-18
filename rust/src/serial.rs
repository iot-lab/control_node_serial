// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Serial port of the control node: raw, 500000 bauds, blocking reads of
//! at least one byte

use std::ffi::CString;
use std::fs::File;
use std::os::fd::FromRawFd;

use crate::print_error;

fn errno_msg() -> String {
    crate::outputs::strerror(&std::io::Error::last_os_error())
}

/// Open and configure the TTY; Err with the C return code after an error
/// message
pub fn configure_tty(path: &str) -> Result<File, i32> {
    let cpath = CString::new(path).map_err(|_| -1)?;
    // SAFETY: termios calls on the fd we opened, valid pointers
    unsafe {
        let fd = libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_SYNC);
        if fd == -1 {
            print_error(&format!("Could not open {path}\n"));
            return Err(-1);
        }
        let file = File::from_raw_fd(fd);
        if libc::tcflush(fd, libc::TCIOFLUSH) == -1 {
            print_error(&format!("Error in tcflush: {}\n", errno_msg()));
            return Err(-2);
        }
        let mut tty: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tty) != 0 {
            print_error(&format!("Error in tcgetattr: {}\n", errno_msg()));
            return Err(-3);
        }
        libc::cfmakeraw(&mut tty);
        tty.c_cc[libc::VMIN] = 1;
        tty.c_cc[libc::VTIME] = 0;
        tty.c_cflag &= !libc::CRTSCTS;
        tty.c_cflag &= !libc::HUPCL;
        tty.c_cflag |= libc::CLOCAL;
        if libc::cfsetspeed(&mut tty, libc::B500000) != 0 {
            print_error(&format!(
                "Error while setting terminal speed: {}\n",
                errno_msg()
            ));
            return Err(-4);
        }
        if libc::tcsetattr(fd, libc::TCSAFLUSH, &tty) == -1 {
            print_error(&format!(
                "Error could not set attribute to tty: {}\n",
                errno_msg()
            ));
            return Err(-5);
        }
        Ok(file)
    }
}
