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

#include <gtest/gtest.h>
#include <algorithm>
#include <string>

#include "mock_fprintf.h"  // include before other includes

#include <unistd.h>
#include <math.h>
#include <arpa/inet.h>
#include <netinet/in.h>

#include "json_measures.c"

#define TMP_DIR "/tmp"


static std::string read_file(const char *path)
{
        std::string content;
        char buf[512];
        size_t n;
        FILE *file = fopen(path, "r");
        if (file == NULL)
                return content;
        while ((n = fread(buf, 1, sizeof(buf), file)) > 0)
                content.append(buf, n);
        fclose(file);
        return content;
}

/* Listening TCP socket on a free port of 127.0.0.1 */
static int listen_socket(char *addr, size_t addr_size)
{
        struct sockaddr_in sin;
        socklen_t len = sizeof(sin);
        int fd = socket(AF_INET, SOCK_STREAM, 0);

        memset(&sin, 0, sizeof(sin));
        sin.sin_family = AF_INET;
        sin.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        sin.sin_port = 0;
        if (bind(fd, (struct sockaddr *)&sin, sizeof(sin)) ||
                        listen(fd, 1) ||
                        getsockname(fd, (struct sockaddr *)&sin, &len)) {
                close(fd);
                return -1;
        }
        snprintf(addr, addr_size, "127.0.0.1:%u", ntohs(sin.sin_port));
        return fd;
}

static std::string recv_lines(int fd, size_t expected_len)
{
        std::string content;
        char buf[512];
        ssize_t n;
        while (content.size() < expected_len &&
                        (n = recv(fd, buf, sizeof(buf), 0)) > 0)
                content.append(buf, (size_t)n);
        return content;
}


TEST(json_streams, names)
{
        ASSERT_STREQ("consumption", json_stream_name(JSON_CONSUMPTION));
        ASSERT_STREQ("sniffer", json_stream_name(JSON_SNIFFER));
        ASSERT_EQ(NULL, json_stream_name(JSON_STREAMS_NUM));

        ASSERT_EQ(JSON_RADIO, json_stream_from_name("radio"));
        ASSERT_EQ(JSON_EVENT, json_stream_from_name("event"));
        ASSERT_EQ(-1, json_stream_from_name("unknown"));
}


TEST(json_format, consumption)
{
        char buf[256];
        size_t len;

        len = json_format_consumption(buf, sizeof(buf), 0, 15, 42,
                        0.25, 3.25, 0.5);
        ASSERT_STREQ("{\"timestamp_s\":15,\"timestamp_us\":42,"
                        "\"power\":0.25,\"voltage\":3.25,\"current\":0.5}\n",
                        buf);
        ASSERT_EQ(strlen(buf), len);

        // measures not done are left out
        json_format_consumption(buf, sizeof(buf), 0, 15, 42, NAN, 3.25, NAN);
        ASSERT_STREQ("{\"timestamp_s\":15,\"timestamp_us\":42,"
                        "\"voltage\":3.25}\n", buf);

        // streamed line: stream and time keys
        json_format_consumption(buf, sizeof(buf), 1, 15, 42, 0.25, NAN, NAN);
        ASSERT_STREQ("{\"stream\":\"consumption\",\"time\":\"15.000042\","
                        "\"power\":0.25}\n", buf);
}

TEST(json_format, radio_sniffer_event)
{
        char buf[256];

        json_format_radio(buf, sizeof(buf), 0, 15, 42, 21, -42);
        ASSERT_STREQ("{\"timestamp_s\":15,\"timestamp_us\":42,"
                        "\"channel\":21,\"rssi\":-42}\n", buf);

        json_format_sniffer(buf, sizeof(buf), 0, 15, 42, 11, -91, 255, 1, 12);
        ASSERT_STREQ("{\"timestamp_s\":15,\"timestamp_us\":42,"
                        "\"channel\":11,\"rssi\":-91,\"lqi\":255,"
                        "\"crc_ok\":true,\"length\":12}\n", buf);
        json_format_sniffer(buf, sizeof(buf), 0, 15, 42, 11, -91, 255, 0, 12);
        ASSERT_TRUE(strstr(buf, "\"crc_ok\":false") != NULL);

        json_format_event(buf, sizeof(buf), 1, 15, 42, 1, "gpio1");
        ASSERT_STREQ("{\"stream\":\"event\",\"time\":\"15.000042\","
                        "\"value\":1,\"name\":\"gpio1\"}\n", buf);

        // names are sanitized, NULL is an empty name
        json_format_event(buf, sizeof(buf), 0, 15, 42, 0, "a\"b\\c d");
        ASSERT_TRUE(strstr(buf, "\"name\":\"a_b_c_d\"") != NULL);
        json_format_event(buf, sizeof(buf), 0, 15, 42, 0, NULL);
        ASSERT_TRUE(strstr(buf, "\"name\":\"\"") != NULL);
}

TEST(json_format, buffer_too_small)
{
        char buf[16];
        ASSERT_EQ(0u, json_format_radio(buf, sizeof(buf), 0, 15, 42, 21, -42));
}


TEST(json_measures, files)
{
        const char *paths[JSON_STREAMS_NUM] = {NULL};
        paths[JSON_CONSUMPTION] = TMP_DIR "/json_measures_consumption.jsonl";
        paths[JSON_EVENT] = TMP_DIR "/json_measures_event.jsonl";
        unlink(paths[JSON_CONSUMPTION]);
        unlink(paths[JSON_EVENT]);

        ASSERT_EQ(0, json_measures_start(paths, NULL, 0));
        json_measures_consumption(15, 42, 0.25, NAN, NAN);
        json_measures_consumption(16, 0, 0.5, NAN, NAN);
        json_measures_event(16, 1, 1, "gpio2");
        // no radio file: dropped
        json_measures_radio(16, 2, 21, -42);
        ASSERT_EQ(0, json_measures_stop());

        ASSERT_EQ("{\"timestamp_s\":15,\"timestamp_us\":42,\"power\":0.25}\n"
                  "{\"timestamp_s\":16,\"timestamp_us\":0,\"power\":0.5}\n",
                  read_file(paths[JSON_CONSUMPTION]));
        ASSERT_EQ("{\"timestamp_s\":16,\"timestamp_us\":1,\"value\":1,"
                  "\"name\":\"gpio2\"}\n", read_file(paths[JSON_EVENT]));

        // after stop: no output, no crash
        json_measures_consumption(17, 0, 0.5, NAN, NAN);
        std::string content = read_file(paths[JSON_CONSUMPTION]);
        ASSERT_EQ(2, std::count(content.begin(), content.end(), '\n'));

        unlink(paths[JSON_CONSUMPTION]);
        unlink(paths[JSON_EVENT]);
}

TEST(json_measures, start_errors)
{
        const char *paths[JSON_STREAMS_NUM] = {NULL};

        paths[JSON_RADIO] = "/non/existing/dir/radio.jsonl";
        ASSERT_EQ(-1, json_measures_start(paths, NULL, 0));
        ASSERT_EQ(0, json_state.started);

        ASSERT_EQ(-1, json_measures_start(NULL, "no_port", 0));
        ASSERT_EQ(-1, json_measures_start(NULL, ":5170", 0));
        ASSERT_EQ(-1, json_measures_start(NULL, "localhost:", 0));
        ASSERT_EQ(0, json_state.started);

        // nothing to output is valid
        ASSERT_EQ(0, json_measures_start(NULL, NULL, 0));
        ASSERT_EQ(0, json_measures_stop());
}

TEST(json_measures, streaming)
{
        char addr[64];
        int server = listen_socket(addr, sizeof(addr));
        ASSERT_NE(-1, server);

        ASSERT_EQ(0, json_measures_start(NULL, addr, 0));
        int client = accept(server, NULL, NULL);
        ASSERT_NE(-1, client);

        json_measures_consumption(15, 42, 0.25, NAN, NAN);
        json_measures_radio(15, 43, 21, -42);
        // sniffer packets are not streamed
        json_measures_sniffer(15, 44, 11, -91, 255, 1, 12);
        json_measures_event(15, 45, 0, "gpio1");

        std::string expected =
                "{\"stream\":\"consumption\",\"time\":\"15.000042\","
                "\"power\":0.25}\n"
                "{\"stream\":\"radio\",\"time\":\"15.000043\","
                "\"channel\":21,\"rssi\":-42}\n"
                "{\"stream\":\"event\",\"time\":\"15.000045\","
                "\"value\":0,\"name\":\"gpio1\"}\n";
        ASSERT_EQ(expected, recv_lines(client, expected.size()));

        ASSERT_EQ(0, json_measures_stop());
        close(client);
        close(server);
}

TEST(json_measures, streaming_without_server)
{
        char addr[64];
        int server = listen_socket(addr, sizeof(addr));
        ASSERT_NE(-1, server);
        close(server);  // nobody listens on this port anymore

        // lines are dropped, measures go on
        ASSERT_EQ(0, json_measures_start(NULL, addr, 0));
        for (int i = 0; i < 100; i++)
                json_measures_consumption(15, (uint32_t)i, 0.25, NAN, NAN);
        ASSERT_EQ(0, json_measures_stop());
}

TEST(json_measures, streaming_downsampled)
{
        char addr[64];
        int server = listen_socket(addr, sizeof(addr));
        ASSERT_NE(-1, server);

        const char *paths[JSON_STREAMS_NUM] = {NULL};
        paths[JSON_CONSUMPTION] = TMP_DIR "/json_measures_downsampled.jsonl";
        unlink(paths[JSON_CONSUMPTION]);

        // 100 ms windows
        ASSERT_EQ(0, json_measures_start(paths, addr, 100));
        int client = accept(server, NULL, NULL);
        ASSERT_NE(-1, client);

        // window [15.000, 15.100): power mean 0.25, voltage only once
        json_measures_consumption(15, 10000, 0.2, 3.0, NAN);
        json_measures_consumption(15, 90000, 0.3, NAN, NAN);
        // window [15.100, 15.200): sent when the next window starts
        json_measures_consumption(15, 150000, 0.5, NAN, NAN);
        // window [16.000, 16.100): sent on stop
        json_measures_consumption(16, 0, 1.0, NAN, NAN);
        // events and radio are not downsampled
        json_measures_event(16, 1, 1, "gpio1");
        ASSERT_EQ(0, json_measures_stop());

        std::string expected =
                "{\"stream\":\"consumption\",\"time\":\"15.000000\","
                "\"power\":0.25,\"voltage\":3}\n"
                "{\"stream\":\"consumption\",\"time\":\"15.100000\","
                "\"power\":0.5}\n"
                "{\"stream\":\"event\",\"time\":\"16.000001\","
                "\"value\":1,\"name\":\"gpio1\"}\n"
                "{\"stream\":\"consumption\",\"time\":\"16.000000\","
                "\"power\":1}\n";
        ASSERT_EQ(expected, recv_lines(client, expected.size()));

        // the file keeps all the measures
        std::string content = read_file(paths[JSON_CONSUMPTION]);
        ASSERT_EQ(4, std::count(content.begin(), content.end(), '\n'));

        unlink(paths[JSON_CONSUMPTION]);
        close(client);
        close(server);
}

TEST(json_measures, address_errors)
{
        // longer than the host buffer
        std::string addr(300, 'a');
        addr += ":5170";
        ASSERT_EQ(-1, json_measures_start(NULL, addr.c_str(), 0));
        ASSERT_EQ(0, json_state.started);

        // a port name, not a number (AI_NUMERICSERV): no connection, the
        // lines are dropped, the measures go on
        ASSERT_EQ(0, json_measures_start(NULL, "127.0.0.1:http", 0));
        ASSERT_EQ(0, json_state.connected);
        json_measures_consumption(15, 0, 0.25, NAN, NAN);
        ASSERT_EQ(0, json_measures_stop());
}

TEST(json_measures, radio_and_sniffer_files)
{
        const char *paths[JSON_STREAMS_NUM] = {NULL};
        paths[JSON_RADIO] = TMP_DIR "/json_measures_radio.jsonl";
        paths[JSON_SNIFFER] = TMP_DIR "/json_measures_sniffer.jsonl";
        unlink(paths[JSON_RADIO]);
        unlink(paths[JSON_SNIFFER]);

        ASSERT_EQ(0, json_measures_start(paths, NULL, 0));
        json_measures_radio(15, 1, 21, -42);
        json_measures_sniffer(15, 2, 11, -91, 255, 1, 12);
        // no consumption file: dropped
        json_measures_consumption(15, 3, 0.25, NAN, NAN);
        ASSERT_EQ(0, json_measures_stop());

        ASSERT_EQ("{\"timestamp_s\":15,\"timestamp_us\":1,\"channel\":21,"
                  "\"rssi\":-42}\n", read_file(paths[JSON_RADIO]));
        std::string sniffer = read_file(paths[JSON_SNIFFER]);
        ASSERT_EQ(1, std::count(sniffer.begin(), sniffer.end(), '\n'));
        ASSERT_NE(std::string::npos, sniffer.find("\"lqi\":255"));

        unlink(paths[JSON_RADIO]);
        unlink(paths[JSON_SNIFFER]);
}

TEST(json_measures, periodic_flush)
{
        const char *paths[JSON_STREAMS_NUM] = {NULL};
        paths[JSON_EVENT] = TMP_DIR "/json_measures_flush.jsonl";
        unlink(paths[JSON_EVENT]);

        ASSERT_EQ(0, json_measures_start(paths, NULL, 0));
        // the last flush was a period ago: this line is flushed at once
        json_state.last_flush -= FLUSH_PERIOD_S;
        json_measures_event(15, 1, 1, "gpio1");
        ASSERT_EQ("{\"timestamp_s\":15,\"timestamp_us\":1,\"value\":1,"
                  "\"name\":\"gpio1\"}\n", read_file(paths[JSON_EVENT]));
        ASSERT_EQ(0, json_measures_stop());
        unlink(paths[JSON_EVENT]);
}
