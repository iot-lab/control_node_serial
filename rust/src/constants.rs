// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Frame types and configuration values of the control node protocol

pub const SYNC_BYTE: u8 = 0x80;
pub const ASYNC_FRAME_MASK: u8 = 0xF0;

// Commands
pub const OPEN_NODE_STOP: u8 = 0x10;
pub const OPEN_NODE_START: u8 = 0x11;
pub const SET_TIME: u8 = 0x20;
pub const SET_NODE_ID: u8 = 0x21;
pub const GREEN_LED_ON: u8 = 0x35;
pub const GREEN_LED_BLINK: u8 = 0x36;
pub const CONFIG_RADIO_STOP: u8 = 0xC0;
pub const CONFIG_RADIO_MEAS: u8 = 0xC1;
pub const CONFIG_RADIO_SNIFFER: u8 = 0xC3;
pub const CONFIG_CONSUMPTION: u8 = 0xCC;
pub const CONFIG_GPIO: u8 = 0xCD;

// Asynchronous frames
pub const ACK_FRAME: u8 = 0xFA;
pub const RADIO_MEAS_FRAME: u8 = 0xF1;
pub const RADIO_SNIFFER_FRAME: u8 = 0xF3;
pub const CONSUMPTION_FRAME: u8 = 0xFC;
pub const EVENT_FRAME: u8 = 0xFE;
pub const LOGGER_FRAME: u8 = 0xEE;

// Test commands
pub const TEST_GPIO: u8 = 0x71;
pub const TEST_I2C2: u8 = 0x72;
pub const TEST_RADIO_PING_PONG: u8 = 0x73;
pub const TEST_PPS: u8 = 0x74;
pub const TEST_GOT_PPS: u8 = 0x76;

pub const ACK: u8 = 0xA;
pub const NACK: u8 = 0x2;

pub const BATTERY: u8 = 0x0;
pub const DC_CHARGE: u8 = 0x1;
pub const DC_NO_CHARGE: u8 = 0x2;

pub const STOP: u8 = 0x0;
pub const START: u8 = 0x1;

// GPIO events: lines mask; source 0 of an event is the PPS, source n the
// control node line n
pub const GPIO_EVENT_PPS: u8 = 1 << 0;
pub const GPIO_EVENT_GPIO1: u8 = 1 << 1;
pub const GPIO_EVENT_GPIO2: u8 = 1 << 2;
pub const GPIO_SOURCE_PPS: u32 = 0;

// Consumption configuration
pub const MEASURE_POWER: u8 = 1 << 0;
pub const MEASURE_VOLTAGE: u8 = 1 << 1;
pub const MEASURE_CURRENT: u8 = 1 << 2;
pub const PW_SRC_3_3V: u8 = 1 << 4;
pub const PW_SRC_5V: u8 = 1 << 5;
pub const PW_SRC_BATT: u8 = 1 << 6;

/// INA226 conversion periods, in us, by configuration value
pub const PERIODS: [(&str, u8); 8] = [
    ("140", 0),
    ("204", 1),
    ("332", 2),
    ("588", 3),
    ("1100", 4),
    ("2116", 5),
    ("4156", 6),
    ("8244", 7),
];

/// INA226 averages, by configuration value
pub const AVERAGES: [(&str, u8); 8] = [
    ("1", 0 << 4),
    ("4", 1 << 4),
    ("16", 2 << 4),
    ("64", 3 << 4),
    ("128", 4 << 4),
    ("256", 5 << 4),
    ("512", 6 << 4),
    ("1024", 7 << 4),
];

/// Radio transmission powers of the AT86RF231 (index in the phy.h table)
pub const RADIO_POWERS: [(&str, u8); 16] = [
    ("3dBm", 38),
    ("2.8dBm", 37),
    ("2.3dBm", 36),
    ("1.8dBm", 34),
    ("1.3dBm", 33),
    ("0.7dBm", 31),
    ("0dBm", 30),
    ("-1dBm", 29),
    ("-2dBm", 28),
    ("-3dBm", 27),
    ("-4dBm", 26),
    ("-5dBm", 25),
    ("-7dBm", 23),
    ("-9dBm", 21),
    ("-12dBm", 18),
    ("-17dBm", 13),
];
