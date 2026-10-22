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

#include <unistd.h>
#include <errno.h>
#include <stdio.h>
#include <ctype.h>
#include <stdlib.h>
#include <string.h>
#include <signal.h>
#include <pthread.h>

#include "common.h"
#include "serial.h"
#include "command_reader.h"
#include "decode.h"
#include "measures_handler.h"
#include "sniffer_server.h"

#define TTY_PATH "/dev/ttyCN"


static void usage(char *program_name)
{
    PRINT_ERROR("Usage: %s [-d] [-t tty_path] [-c oml_config_file] "
            "[-j stream=path]... [-s host:port [-p period_ms]]\n",
            program_name);
    PRINT_ERROR("  %c: debug mode, print measures\n", 'd');
    PRINT_ERROR("  %c: Set tty path. Default %s\n", 't', TTY_PATH);
    PRINT_ERROR("  %c: OML config file path.\n", 'c');
    PRINT_ERROR("  %c: JSON lines file of a stream "
            "(consumption, radio, event, sniffer), repeatable.\n", 'j');
    PRINT_ERROR("  %c: Streaming socket address, JSON lines.\n", 's');
    PRINT_ERROR("  %c: Streamed consumption downsampling period (ms).\n", 'p');
}

/* "<stream>=<path>" */
static int parse_json_path(char *arg, const char *json_paths[])
{
    char *sep = strchr(arg, '=');
    int stream;

    if (sep == NULL || sep[1] == '\0') {
        PRINT_ERROR("Invalid JSON output '%s', expected stream=path\n", arg);
        return -1;
    }
    *sep = '\0';
    stream = json_stream_from_name(arg);
    if (stream < 0) {
        PRINT_ERROR("Unknown stream '%s'\n", arg);
        return -1;
    }
    json_paths[stream] = sep + 1;
    return 0;
}

/*
 * SIGTERM and SIGINT are handled by a thread: exit() runs the atexit
 * handlers there, outputs are flushed and closed (not from a signal handler).
 * The signals must be blocked before the other threads are created.
 */
static sigset_t exit_signals;

static void *exit_signals_thread(void *attr)
{
    int sig;
    (void)attr;
    sigwait(&exit_signals, &sig);
    exit(0);
    return NULL;
}

static int handle_exit_signals(void)
{
    pthread_t thread;

    sigemptyset(&exit_signals);
    sigaddset(&exit_signals, SIGTERM);
    sigaddset(&exit_signals, SIGINT);
    if (pthread_sigmask(SIG_BLOCK, &exit_signals, NULL))
        return -1;
    if (pthread_create(&thread, NULL, exit_signals_thread, NULL))
        return -1;
    return pthread_detach(thread);
}

int main(int argc, char *argv[])
{
    int serial_fd  = 0;
    unsigned char rx_buff[2048];
    int ret;


    int print_measures = 0;
    char *tty_path = TTY_PATH;
    char *oml_config_file_path = NULL;
    const char *json_paths[JSON_STREAMS_NUM] = {NULL};
    const char *socket_addr = NULL;
    long stream_period_ms = 0;
    char *end = NULL;
    char c;
    opterr = 0;

    while ((c = getopt(argc, argv, "dt:c:j:s:p:")) != (char)-1) {
        switch (c) {
            case 'd':
                print_measures = 1;
                break;
            case 't':
                tty_path = optarg;
                break;
            case 'c':
                oml_config_file_path = optarg;
                break;
            case 'j':
                if (parse_json_path(optarg, json_paths)) {
                    usage(argv[0]);
                    return EINVAL;
                }
                break;
            case 's':
                socket_addr = optarg;
                break;
            case 'p':
                stream_period_ms = strtol(optarg, &end, 10);
                if (*optarg == '\0' || *end != '\0' ||
                        stream_period_ms <= 0 || stream_period_ms > 3600000) {
                    PRINT_ERROR("Invalid period '%s'\n", optarg);
                    usage(argv[0]);
                    return EINVAL;
                }
                break;
            case '?':
                if (optopt == 't' || optopt == 'c' || optopt == 'j' ||
                        optopt == 's' || optopt == 'p')
                    PRINT_ERROR("Option -%c requires an " \
                            "argument.\n", optopt);
                else if (isprint(optopt))
                    PRINT_ERROR("Unknown option `-%c`.\n", \
                            optopt);
                else
                    PRINT_ERROR("Unknown option character" \
                            "`\\x%x`.\n", optopt);
                usage(argv[0]);
                return EINVAL;
            default:
                usage(argv[0]);
                return EINVAL;
        }
    }

    if (0 >= (serial_fd = configure_tty(tty_path))) {
        PRINT_ERROR("Could not open and configure TTY %s\n", tty_path);
        close(serial_fd);
        return -1;
    }

    if (handle_exit_signals()) {
        PRINT_ERROR("Could not handle exit signals\n");
        return -1;
    }

    // measures outputs
    if (measures_handler_start(print_measures, oml_config_file_path,
                json_paths, socket_addr, (uint32_t)stream_period_ms)) {
        PRINT_ERROR("Could not start the measures outputs\n");
        return -1;
    }
    atexit(measures_handler_stop);

    // stdin parsing
    command_reader_start(serial_fd);
    // stdin parsing
    sniffer_server_start();

    // serial reader
    do {
        ret = receive_data(serial_fd, rx_buff, sizeof(rx_buff),
                decode_pkt);
    } while (ret > 0);
    PRINT_ERROR("Exit %s: Serial read returned %d\n", argv[0], ret);


    return 1;
}
