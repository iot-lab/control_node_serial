// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! The PPK2 data interface read with usbfs (/dev/bus/usb), several large
//! bulk transfers in flight, instead of the cdc_acm serial port.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use control_node_serial::ppk2::Port;

/// Data interface of the PPK2 (CDC data class) and its endpoints
pub const DATA_INTERFACE: u32 = 2;
pub const EP_IN: u8 = 0x81;
pub const EP_OUT: u8 = 0x01;

const URB_TYPE_BULK: u8 = 3;

#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: libc::c_int,
    flags: libc::c_uint,
    buffer: *mut libc::c_void,
    buffer_length: libc::c_int,
    actual_length: libc::c_int,
    start_frame: libc::c_int,
    number_of_packets: libc::c_int,
    error_count: libc::c_int,
    signr: libc::c_uint,
    usercontext: *mut libc::c_void,
}

#[repr(C)]
struct BulkTransfer {
    ep: libc::c_uint,
    len: libc::c_uint,
    timeout: libc::c_uint,
    data: *mut libc::c_void,
}

#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

/// Control interface of the PPK2 (CDC ACM)
pub const CONTROL_INTERFACE: u16 = 1;

#[repr(C)]
struct DisconnectClaim {
    interface: libc::c_uint,
    flags: libc::c_uint,
    driver: [libc::c_char; 256],
}

const fn ioc(dir: u32, nr: u32, size: usize) -> libc::Ioctl {
    ((dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr) as libc::Ioctl
}
const WRITE: u32 = 1;
const READ: u32 = 2;
const USBDEVFS_CONTROL: libc::Ioctl = ioc(READ | WRITE, 0, std::mem::size_of::<CtrlTransfer>());
const USBDEVFS_BULK: libc::Ioctl = ioc(READ | WRITE, 2, std::mem::size_of::<BulkTransfer>());
const USBDEVFS_SUBMITURB: libc::Ioctl = ioc(READ, 10, std::mem::size_of::<Urb>());
const USBDEVFS_REAPURBNDELAY: libc::Ioctl = ioc(WRITE, 13, std::mem::size_of::<usize>());
const USBDEVFS_RELEASEINTERFACE: libc::Ioctl = ioc(READ, 16, std::mem::size_of::<u32>());
const USBDEVFS_DISCARDURB: libc::Ioctl = ioc(0, 11, 0);
const USBDEVFS_DISCONNECT_CLAIM: libc::Ioctl =
    ioc(READ, 27, std::mem::size_of::<DisconnectClaim>());

/// The PPK2 data interface claimed from usbfs
pub struct UsbBulk {
    dev: File,
    // boxed: the kernel keeps the address of each URB in flight, a Vec
    // growing or moving must not move them
    #[allow(clippy::vec_box)]
    urbs: Vec<Box<Urb>>,
    buffers: Vec<Vec<u8>>,
    /// Data of a reaped transfer not yet returned by receive()
    leftover: Vec<u8>,
}

fn check(ret: libc::c_int) -> io::Result<()> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl UsbBulk {
    /// Open the device of the sysfs USB device directory (such as
    /// /sys/bus/usb/devices/1-1.2), detach cdc_acm from its data
    /// interface and claim it; `urbs` transfers of `size` bytes in flight
    pub fn open<P: AsRef<Path>>(sysfs_device: P, urbs: usize, size: usize) -> io::Result<Self> {
        let dir = sysfs_device.as_ref();
        let read = |name: &str| -> io::Result<u32> {
            std::fs::read_to_string(dir.join(name))?
                .trim()
                .parse()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {e}")))
        };
        let path = format!("/dev/bus/usb/{:03}/{:03}", read("busnum")?, read("devnum")?);
        let dev = OpenOptions::new().read(true).write(true).open(&path)?;
        let mut claim = DisconnectClaim {
            interface: DATA_INTERFACE,
            flags: 0,
            driver: [0; 256],
        };
        // SAFETY: claim is a valid usbdevfs_disconnect_claim
        check(unsafe { libc::ioctl(dev.as_raw_fd(), USBDEVFS_DISCONNECT_CLAIM, &mut claim) })?;
        // CDC SET_CONTROL_LINE_STATE, DTR and RTS: the device sends
        // nothing before (cdc_acm does it when the tty is opened)
        let mut ctrl = CtrlTransfer {
            request_type: 0x21,
            request: 0x22,
            value: 0x03,
            index: CONTROL_INTERFACE,
            length: 0,
            timeout: 1000,
            data: std::ptr::null_mut(),
        };
        // SAFETY: ctrl is a valid usbdevfs_ctrltransfer without data
        check(unsafe { libc::ioctl(dev.as_raw_fd(), USBDEVFS_CONTROL, &mut ctrl) })?;
        let mut bulk = Self {
            dev,
            urbs: Vec::new(),
            buffers: Vec::new(),
            leftover: Vec::new(),
        };
        for index in 0..urbs {
            bulk.buffers.push(vec![0u8; size]);
            bulk.urbs.push(Box::new(Urb {
                kind: URB_TYPE_BULK,
                endpoint: EP_IN,
                status: 0,
                flags: 0,
                buffer: std::ptr::null_mut(),
                buffer_length: 0,
                actual_length: 0,
                start_frame: 0,
                number_of_packets: 0,
                error_count: 0,
                signr: 0,
                usercontext: index as *mut libc::c_void,
            }));
            bulk.submit(index)?;
        }
        Ok(bulk)
    }

    fn submit(&mut self, index: usize) -> io::Result<()> {
        let buffer = &mut self.buffers[index];
        let urb = &mut self.urbs[index];
        urb.buffer = buffer.as_mut_ptr().cast();
        urb.buffer_length = buffer.len() as libc::c_int;
        urb.actual_length = 0;
        urb.status = 0;
        let ptr: *mut Urb = &mut **urb;
        // SAFETY: the urb and its buffer live in self until reaped or discarded
        check(unsafe { libc::ioctl(self.dev.as_raw_fd(), USBDEVFS_SUBMITURB, ptr) })
    }
}

impl Port for UsbBulk {
    /// Send a command on the bulk out endpoint
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut data = bytes.to_vec();
        let mut transfer = BulkTransfer {
            ep: libc::c_uint::from(EP_OUT),
            len: data.len() as libc::c_uint,
            timeout: 1000,
            data: data.as_mut_ptr().cast(),
        };
        // SAFETY: transfer points to data, alive during the call
        check(unsafe { libc::ioctl(self.dev.as_raw_fd(), USBDEVFS_BULK, &mut transfer) })
    }

    /// Data of the next completed transfer, 0 after 100 ms without one
    fn receive(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.leftover.is_empty() {
            let mut pfd = libc::pollfd {
                fd: self.dev.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one valid pollfd
            let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
            if ready < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut reaped: *mut Urb = std::ptr::null_mut();
            // SAFETY: the kernel writes the address of one of our urbs
            let ret =
                unsafe { libc::ioctl(self.dev.as_raw_fd(), USBDEVFS_REAPURBNDELAY, &mut reaped) };
            if ret < 0 {
                let err = io::Error::last_os_error();
                return if err.raw_os_error() == Some(libc::EAGAIN) {
                    Ok(0)
                } else {
                    Err(err)
                };
            }
            // SAFETY: reaped is one of the boxed urbs of self
            let (index, status, actual) = unsafe {
                (
                    (*reaped).usercontext as usize,
                    (*reaped).status,
                    (*reaped).actual_length as usize,
                )
            };
            if status != 0 {
                return Err(io::Error::other(format!("bulk in status {status}")));
            }
            self.leftover
                .extend_from_slice(&self.buffers[index][..actual]);
            self.submit(index)?;
        }
        let n = self.leftover.len().min(buf.len());
        buf[..n].copy_from_slice(&self.leftover[..n]);
        self.leftover.drain(..n);
        Ok(n)
    }
}

impl Drop for UsbBulk {
    fn drop(&mut self) {
        let fd = self.dev.as_raw_fd();
        for urb in &mut self.urbs {
            let ptr: *mut Urb = &mut **urb;
            // SAFETY: discard then reap the urbs still in flight before freeing them
            unsafe { libc::ioctl(fd, USBDEVFS_DISCARDURB, ptr) };
        }
        for _ in 0..self.urbs.len() {
            let mut reaped: *mut Urb = std::ptr::null_mut();
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: as in receive()
            unsafe {
                libc::poll(&mut pfd, 1, 200);
                libc::ioctl(fd, USBDEVFS_REAPURBNDELAY, &mut reaped);
            }
        }
        let mut interface = DATA_INTERFACE;
        // SAFETY: plain integer argument
        unsafe { libc::ioctl(fd, USBDEVFS_RELEASEINTERFACE, &mut interface) };
    }
}
