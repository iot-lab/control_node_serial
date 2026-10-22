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

#include <stdio.h>
#include <stdarg.h>
#include <string.h>
#include <errno.h>
#include <math.h>
#include <time.h>
#include <unistd.h>
#include <fcntl.h>
#include <netdb.h>
#include <sys/types.h>
#include <sys/socket.h>
#include <pthread.h>

#include "json_measures.h"
#include "common.h"

#define LINE_MAX_LEN   256
#define HOST_MAX_LEN   256
#define PORT_MAX_LEN   16
#define NAME_MAX_LEN   32

/* Files are flushed at most every FLUSH_PERIOD_S: not on every line */
#define FLUSH_PERIOD_S     1
/* A failed socket connection is retried at most every RECONNECT_PERIOD_S */
#define RECONNECT_PERIOD_S 1

static const char *stream_names[JSON_STREAMS_NUM] = {
    [JSON_CONSUMPTION] = "consumption",
    [JSON_RADIO]       = "radio",
    [JSON_EVENT]       = "event",
    [JSON_SNIFFER]     = "sniffer",
};

/* Measures come from the serial thread, the stop from the exit path */
static pthread_mutex_t json_mutex = PTHREAD_MUTEX_INITIALIZER;

static struct {
    int started;
    FILE *files[JSON_STREAMS_NUM];
    time_t last_flush;

    int streaming;
    char host[HOST_MAX_LEN];
    char port[PORT_MAX_LEN];
    int sock;
    int connected;
    time_t last_connect;

    /* Streamed consumption: mean over windows of period_us, 0 for none */
    uint64_t period_us;
    struct {
        int pending;
        uint64_t window;
        double sum[3];
        uint32_t count[3];
    } consumption;
} json_state = {
    .sock = -1,
};


const char *json_stream_name(enum json_stream stream)
{
    if (stream >= JSON_STREAMS_NUM)
        return NULL;
    return stream_names[stream];
}

int json_stream_from_name(const char *name)
{
    for (int i = 0; i < JSON_STREAMS_NUM; i++) {
        if (strcmp(name, stream_names[i]) == 0)
            return i;
    }
    return -1;
}

static time_t monotonic_s(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return now.tv_sec;
}

/*
 * Formatting
 */

struct line {
    char *buf;
    size_t size;
    size_t len;
    int overflow;
    int first_key;
};

static void line_append(struct line *line, const char *fmt, ...)
{
    va_list ap;
    int n;

    if (line->overflow)
        return;

    va_start(ap, fmt);
    n = vsnprintf(line->buf + line->len, line->size - line->len, fmt, ap);
    va_end(ap);

    if (n < 0 || (size_t)n >= line->size - line->len) {
        line->overflow = 1;
        return;
    }
    line->len += (size_t)n;
}

static void line_key(struct line *line, const char *key)
{
    line_append(line, "%s\"%s\":", line->first_key ? "" : ",", key);
    line->first_key = 0;
}

static void line_begin(struct line *line, char *buf, size_t size,
                       int stream_key, enum json_stream stream,
                       uint32_t timestamp_s, uint32_t timestamp_us)
{
    line->buf = buf;
    line->size = size;
    line->len = 0;
    line->overflow = 0;
    line->first_key = 1;

    line_append(line, "{");
    if (stream_key) {
        /* streamed lines: one "time" key, the record time of Fluent Bit */
        line_key(line, "stream");
        line_append(line, "\"%s\"", stream_names[stream]);
        line_key(line, "time");
        line_append(line, "\"%u.%06u\"", timestamp_s, timestamp_us);
    } else {
        line_key(line, "timestamp_s");
        line_append(line, "%u", timestamp_s);
        line_key(line, "timestamp_us");
        line_append(line, "%u", timestamp_us);
    }
}

static size_t line_end(struct line *line)
{
    line_append(line, "}\n");
    return line->overflow ? 0 : line->len;
}

/* NaN values (measure not done) are left out */
static void line_double(struct line *line, const char *key, double value)
{
    if (isnan(value))
        return;
    line_key(line, key);
    line_append(line, "%.9g", value);
}

/* Names are internal identifiers: keep [A-Za-z0-9_.-], replace the rest */
static void line_name(struct line *line, const char *key, const char *value)
{
    char name[NAME_MAX_LEN];
    size_t i;

    if (value == NULL)
        value = "";
    for (i = 0; value[i] != '\0' && i < sizeof(name) - 1; i++) {
        char c = value[i];
        int valid = ((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                     (c >= '0' && c <= '9') || c == '_' || c == '.' ||
                     c == '-');
        name[i] = valid ? c : '_';
    }
    name[i] = '\0';

    line_key(line, key);
    line_append(line, "\"%s\"", name);
}

size_t json_format_consumption(char *buf, size_t size, int stream_key,
                               uint32_t timestamp_s, uint32_t timestamp_us,
                               double power, double voltage, double current)
{
    struct line line;
    line_begin(&line, buf, size, stream_key, JSON_CONSUMPTION,
               timestamp_s, timestamp_us);
    line_double(&line, "power", power);
    line_double(&line, "voltage", voltage);
    line_double(&line, "current", current);
    return line_end(&line);
}

size_t json_format_radio(char *buf, size_t size, int stream_key,
                         uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t channel, int32_t rssi)
{
    struct line line;
    line_begin(&line, buf, size, stream_key, JSON_RADIO,
               timestamp_s, timestamp_us);
    line_key(&line, "channel");
    line_append(&line, "%u", channel);
    line_key(&line, "rssi");
    line_append(&line, "%d", rssi);
    return line_end(&line);
}

size_t json_format_sniffer(char *buf, size_t size, int stream_key,
                           uint32_t timestamp_s, uint32_t timestamp_us,
                           uint32_t channel, int32_t rssi, uint32_t lqi,
                           uint8_t crc_ok, uint32_t length)
{
    struct line line;
    line_begin(&line, buf, size, stream_key, JSON_SNIFFER,
               timestamp_s, timestamp_us);
    line_key(&line, "channel");
    line_append(&line, "%u", channel);
    line_key(&line, "rssi");
    line_append(&line, "%d", rssi);
    line_key(&line, "lqi");
    line_append(&line, "%u", lqi);
    line_key(&line, "crc_ok");
    line_append(&line, "%s", crc_ok ? "true" : "false");
    line_key(&line, "length");
    line_append(&line, "%u", length);
    return line_end(&line);
}

size_t json_format_event(char *buf, size_t size, int stream_key,
                         uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t value, const char *name)
{
    struct line line;
    line_begin(&line, buf, size, stream_key, JSON_EVENT,
               timestamp_s, timestamp_us);
    line_key(&line, "value");
    line_append(&line, "%u", value);
    line_name(&line, "name", name);
    return line_end(&line);
}

/*
 * Streaming socket
 */

static int parse_socket_addr(const char *addr)
{
    const char *colon = strrchr(addr, ':');
    size_t host_len;

    if (colon == NULL || colon == addr || colon[1] == '\0') {
        PRINT_ERROR("Invalid streaming address '%s', expected host:port\n",
                    addr);
        return -1;
    }
    host_len = (size_t)(colon - addr);
    if (host_len >= sizeof(json_state.host) ||
            strlen(colon + 1) >= sizeof(json_state.port)) {
        PRINT_ERROR("Streaming address too long '%s'\n", addr);
        return -1;
    }
    memcpy(json_state.host, addr, host_len);
    json_state.host[host_len] = '\0';
    strcpy(json_state.port, colon + 1);
    return 0;
}

static void socket_close(void)
{
    if (json_state.sock != -1)
        close(json_state.sock);
    json_state.sock = -1;
    json_state.connected = 0;
}

/* Non blocking connection, retried at most every RECONNECT_PERIOD_S */
static void socket_connect(void)
{
    struct addrinfo hints;
    struct addrinfo *res = NULL;
    time_t now = monotonic_s();
    int ret;

    if (json_state.last_connect != 0 &&
            now - json_state.last_connect < RECONNECT_PERIOD_S)
        return;
    json_state.last_connect = now;

    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_NUMERICSERV;
    ret = getaddrinfo(json_state.host, json_state.port, &hints, &res);
    if (ret != 0) {
        PRINT_ERROR("Streaming address %s:%s: %s\n",
                    json_state.host, json_state.port, gai_strerror(ret));
        return;
    }

    json_state.sock = socket(res->ai_family, res->ai_socktype,
                             res->ai_protocol);
    if (json_state.sock == -1) {
        freeaddrinfo(res);
        return;
    }
    fcntl(json_state.sock, F_SETFL,
          fcntl(json_state.sock, F_GETFL) | O_NONBLOCK);

    ret = connect(json_state.sock, res->ai_addr, res->ai_addrlen);
    freeaddrinfo(res);
    if (ret == 0 || errno == EINPROGRESS)
        json_state.connected = 1;
    else
        socket_close();
}

static void socket_send(const char *line, size_t len)
{
    ssize_t n;

    if (!json_state.connected)
        socket_connect();
    if (!json_state.connected)
        return;

    n = send(json_state.sock, line, len, MSG_NOSIGNAL);
    if (n == (ssize_t)len)
        return;
    if (n == -1 && (errno == EAGAIN || errno == EWOULDBLOCK ||
                    errno == ENOTCONN))
        return;  // not connected yet or full: drop this line

    // partial line or connection error: restart on a clean connection
    socket_close();
}

/*
 * Outputs
 */

static void flush_files(int force)
{
    time_t now = monotonic_s();

    if (!force && now - json_state.last_flush < FLUSH_PERIOD_S)
        return;
    json_state.last_flush = now;
    for (int i = 0; i < JSON_STREAMS_NUM; i++) {
        if (json_state.files[i] != NULL)
            fflush(json_state.files[i]);
    }
}

static void output(enum json_stream stream, const char *file_line,
                   size_t file_len, const char *stream_line,
                   size_t stream_len)
{
    pthread_mutex_lock(&json_mutex);
    if (json_state.started) {
        if (json_state.files[stream] != NULL && file_len != 0) {
            fwrite(file_line, 1, file_len, json_state.files[stream]);
            flush_files(0);
        }
        if (json_state.streaming && stream_len != 0)
            socket_send(stream_line, stream_len);
    }
    pthread_mutex_unlock(&json_mutex);
}

static int need_file_line(enum json_stream stream)
{
    return json_state.started && json_state.files[stream] != NULL;
}

static int need_stream_line(void)
{
    return json_state.started && json_state.streaming;
}

static void stop_outputs(void);

int json_measures_start(const char *paths[JSON_STREAMS_NUM],
                        const char *socket_addr, uint32_t stream_period_ms)
{
    int ret = 0;

    pthread_mutex_lock(&json_mutex);
    stop_outputs();

    for (int i = 0; i < JSON_STREAMS_NUM; i++) {
        if (paths == NULL || paths[i] == NULL)
            continue;
        json_state.files[i] = fopen(paths[i], "w");
        if (json_state.files[i] == NULL) {
            PRINT_ERROR("Could not open %s file %s: %s\n",
                        stream_names[i], paths[i], strerror(errno));
            ret = -1;
            break;
        }
    }

    if (ret == 0 && socket_addr != NULL) {
        ret = parse_socket_addr(socket_addr);
        if (ret == 0) {
            json_state.streaming = 1;
            json_state.period_us = (uint64_t)stream_period_ms * 1000;
            memset(&json_state.consumption, 0,
                   sizeof(json_state.consumption));
            socket_connect();
        }
    }

    if (ret == 0) {
        json_state.last_flush = monotonic_s();
        json_state.started = 1;
    } else {
        stop_outputs();
    }
    pthread_mutex_unlock(&json_mutex);
    return ret;
}

int json_measures_stop(void)
{
    pthread_mutex_lock(&json_mutex);
    stop_outputs();
    pthread_mutex_unlock(&json_mutex);
    return 0;
}

static void send_consumption_window(void);

static void stop_outputs(void)
{
    if (json_state.started && json_state.streaming)
        send_consumption_window();

    for (int i = 0; i < JSON_STREAMS_NUM; i++) {
        if (json_state.files[i] != NULL)
            fclose(json_state.files[i]);
        json_state.files[i] = NULL;
    }
    socket_close();
    json_state.streaming = 0;
    json_state.period_us = 0;
    json_state.last_connect = 0;
    json_state.started = 0;
}

/*
 * Streamed consumption downsampling, called with json_mutex locked
 *
 * Measures are averaged over windows of period_us aligned on the epoch, the
 * line of a window has the window start time. A window is sent when a
 * measure of a later window arrives, and on stop.
 */
static void send_consumption_window(void)
{
    char line[LINE_MAX_LEN];
    double mean[3];
    uint64_t start_us;
    size_t len;

    if (!json_state.consumption.pending)
        return;
    for (int i = 0; i < 3; i++) {
        uint32_t count = json_state.consumption.count[i];
        mean[i] = count ? json_state.consumption.sum[i] / count : NAN;
    }
    start_us = json_state.consumption.window * json_state.period_us;
    len = json_format_consumption(line, sizeof(line), 1,
            (uint32_t)(start_us / 1000000), (uint32_t)(start_us % 1000000),
            mean[0], mean[1], mean[2]);
    if (len != 0)
        socket_send(line, len);
    memset(&json_state.consumption, 0, sizeof(json_state.consumption));
}

static void stream_consumption(uint32_t timestamp_s, uint32_t timestamp_us,
                               double power, double voltage, double current)
{
    double values[3] = {power, voltage, current};
    uint64_t time_us = (uint64_t)timestamp_s * 1000000 + timestamp_us;
    uint64_t window = time_us / json_state.period_us;

    if (json_state.consumption.pending &&
            window != json_state.consumption.window)
        send_consumption_window();

    json_state.consumption.pending = 1;
    json_state.consumption.window = window;
    for (int i = 0; i < 3; i++) {
        if (isnan(values[i]))
            continue;
        json_state.consumption.sum[i] += values[i];
        json_state.consumption.count[i]++;
    }
}

void json_measures_consumption(uint32_t timestamp_s, uint32_t timestamp_us,
                               double power, double voltage, double current)
{
    char file_line[LINE_MAX_LEN];
    char stream_line[LINE_MAX_LEN];
    size_t file_len = 0;
    size_t stream_len = 0;

    if (need_file_line(JSON_CONSUMPTION))
        file_len = json_format_consumption(file_line, sizeof(file_line), 0,
                timestamp_s, timestamp_us, power, voltage, current);
    if (need_stream_line() && json_state.period_us == 0)
        stream_len = json_format_consumption(stream_line,
                sizeof(stream_line), 1,
                timestamp_s, timestamp_us, power, voltage, current);
    output(JSON_CONSUMPTION, file_line, file_len, stream_line, stream_len);

    // downsampled streaming
    pthread_mutex_lock(&json_mutex);
    if (json_state.started && json_state.streaming && json_state.period_us)
        stream_consumption(timestamp_s, timestamp_us, power, voltage, current);
    pthread_mutex_unlock(&json_mutex);
}

void json_measures_radio(uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t channel, int32_t rssi)
{
    char file_line[LINE_MAX_LEN];
    char stream_line[LINE_MAX_LEN];
    size_t file_len = 0;
    size_t stream_len = 0;

    if (need_file_line(JSON_RADIO))
        file_len = json_format_radio(file_line, sizeof(file_line), 0,
                timestamp_s, timestamp_us, channel, rssi);
    if (need_stream_line())
        stream_len = json_format_radio(stream_line, sizeof(stream_line), 1,
                timestamp_s, timestamp_us, channel, rssi);
    output(JSON_RADIO, file_line, file_len, stream_line, stream_len);
}

/* Sniffer packets are written to the file only: they are not streamed */
void json_measures_sniffer(uint32_t timestamp_s, uint32_t timestamp_us,
                           uint32_t channel, int32_t rssi, uint32_t lqi,
                           uint8_t crc_ok, uint32_t length)
{
    char file_line[LINE_MAX_LEN];
    size_t file_len = 0;

    if (need_file_line(JSON_SNIFFER))
        file_len = json_format_sniffer(file_line, sizeof(file_line), 0,
                timestamp_s, timestamp_us, channel, rssi, lqi, crc_ok,
                length);
    output(JSON_SNIFFER, file_line, file_len, NULL, 0);
}

void json_measures_event(uint32_t timestamp_s, uint32_t timestamp_us,
                         uint32_t value, const char *name)
{
    char file_line[LINE_MAX_LEN];
    char stream_line[LINE_MAX_LEN];
    size_t file_len = 0;
    size_t stream_len = 0;

    if (need_file_line(JSON_EVENT))
        file_len = json_format_event(file_line, sizeof(file_line), 0,
                timestamp_s, timestamp_us, value, name);
    if (need_stream_line())
        stream_len = json_format_event(stream_line, sizeof(stream_line), 1,
                timestamp_s, timestamp_us, value, name);
    output(JSON_EVENT, file_line, file_len, stream_line, stream_len);
}
