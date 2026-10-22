/*******************************************************************************
# This file is a part of IoT-LAB gateway_code
# Copyright (C) 2015 INRIA (Contact: admin@iot-lab.info)
# Contributor(s) : see AUTHORS file
#
# This software is governed by the CeCILL license under French law
# and abiding by the rules of distribution of free software.  You can  use,
# modify and/ or redistribute the software under the terms of the CeCILL
# license as circulated by CEA, CNRS and INRIA at the following URL
# http://www.cecill.info.
#
# As a counterpart to the access to the source code and  rights to copy,
# modify and redistribute granted by the license, users are provided only
# with a limited warranty  and the software's author,  the holder of the
# economic rights,  and the successive licensors  have only  limited
# liability.
#
# The fact that you are presently reading this means that you have had
# knowledge of the CeCILL license and that you accept its terms.
*******************************************************************************/

#ifndef JSON_MEASURES_H
#define JSON_MEASURES_H

/*
 * Measures as JSON lines, one object per measure:
 *
 *  - written to one file per stream
 *  - and/or sent to a TCP socket (a local Fluent Bit), with a "stream" key
 *    and a "time" key ("<s>.<us>") instead of timestamp_s and timestamp_us.
 *    The socket is non blocking: lines are dropped when it can't take them,
 *    the measures and the files are not delayed. Sniffer packets are not
 *    streamed. The streamed consumption can be downsampled: mean over
 *    windows of stream_period_ms, with the window start time.
 *
 * A measure not done (NaN value) is left out of its line.
 */

#include <stddef.h>
#include <stdint.h>

enum json_stream {
    JSON_CONSUMPTION = 0,
    JSON_RADIO,
    JSON_EVENT,
    JSON_SNIFFER,
    JSON_STREAMS_NUM,
};

/* Name of a stream: "consumption", "radio", "event" or "sniffer" */
const char *json_stream_name(enum json_stream stream);

/* Stream of `name`, -1 if unknown */
int json_stream_from_name(const char *name);

/*
 * Start the outputs
 *
 * paths: file of each stream, NULL for no file
 * socket_addr: "host:port" of the streaming socket, NULL for no streaming
 * stream_period_ms: streamed consumption downsampling period, 0 for none
 *
 * Return 0 on success, -1 if a file can't be opened or the address is
 * invalid. The socket connection is retried when it fails.
 */
int json_measures_start(const char *paths[JSON_STREAMS_NUM],
                        const char *socket_addr, uint32_t stream_period_ms);
int json_measures_stop(void);

void json_measures_consumption(uint32_t timestamp_s, uint32_t timestamp_us,
                               double power, double voltage, double current);
void json_measures_radio(uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t channel, int32_t rssi);
void json_measures_sniffer(uint32_t timestamp_s, uint32_t timestamp_us,
                           uint32_t channel, int32_t rssi, uint32_t lqi,
                           uint8_t crc_ok, uint32_t length);
void json_measures_event(uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t value, const char *name);

/*
 * Format the JSON line of a measure in `buf`, the streamed line ("stream" and
 * "time" keys) if `stream_key` is not 0
 *
 * Return the line length (with its '\n'), or 0 if `buf` is too small.
 */
size_t json_format_consumption(char *buf, size_t size, int stream_key,
                               uint32_t timestamp_s, uint32_t timestamp_us,
                               double power, double voltage, double current);
size_t json_format_radio(char *buf, size_t size, int stream_key,
                         uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t channel, int32_t rssi);
size_t json_format_sniffer(char *buf, size_t size, int stream_key,
                           uint32_t timestamp_s, uint32_t timestamp_us,
                           uint32_t channel, int32_t rssi, uint32_t lqi,
                           uint8_t crc_ok, uint32_t length);
size_t json_format_event(char *buf, size_t size, int stream_key,
                         uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t value, const char *name);

#endif // JSON_MEASURES_H
