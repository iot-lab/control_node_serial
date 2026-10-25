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
#include <unistd.h>

#include "mock_fprintf.h"  // include before other includes

#include "serial.c"


/*
 * mock external function
 */

static ssize_t read_ret = 0;
ssize_t read(int fd, void *buf, size_t count)
{
        return read_ret;
}
TEST(receive_data, bad_return_value_for_read)
{
        int ret;
        errno = 0;
        read_ret = -1;
        ret = receive_data(0, NULL, 0, NULL);
        ASSERT_EQ(-1, ret);

        read_ret = 0;
        ret = receive_data(0, NULL, 0, NULL);
        ASSERT_EQ(0, ret);
}


/* Packets given to the handler by the parser */
static unsigned char handled[8][256];
static size_t handled_len[8];
static int handled_count = 0;
static void handle_pkt_mock(struct pkt *packet)
{
        memcpy(handled[handled_count], packet->data, packet->len);
        handled_len[handled_count] = packet->len;
        handled_count++;
}

TEST(receive_data, packets_split_over_reads)
{
        // garbage, then two packets: 3 bytes, then 2 bytes cut over reads
        unsigned char first[] = {0x00, 0x42, sync_byte, 3, 'a', 'b', 'c',
                sync_byte, 2, 'd'};
        unsigned char second[] = {'e', 0x13};
        state = STATE_IDLE;
        handled_count = 0;

        read_ret = sizeof(first);
        ASSERT_EQ((int)sizeof(first),
                  receive_data(0, first, sizeof(first), handle_pkt_mock));
        ASSERT_EQ(1, handled_count);
        ASSERT_EQ(3u, handled_len[0]);
        ASSERT_EQ(0, memcmp("abc", handled[0], 3));
        ASSERT_EQ(STATE_GET_PAYLOAD, state);

        read_ret = sizeof(second);
        receive_data(0, second, sizeof(second), handle_pkt_mock);
        ASSERT_EQ(2, handled_count);
        ASSERT_EQ(2u, handled_len[1]);
        ASSERT_EQ(0, memcmp("de", handled[1], 2));
        // trailing byte without sync: dropped
        ASSERT_EQ(STATE_IDLE, state);
}

TEST(parse_rx_data, no_sync_byte_dropped)
{
        unsigned char data[] = {0x01, 0x02, 0x03};
        state = STATE_IDLE;
        handled_count = 0;
        parse_rx_data(data, sizeof(data), handle_pkt_mock);
        ASSERT_EQ(0, handled_count);
        ASSERT_EQ(STATE_IDLE, state);
}

TEST(parse_rx_data, length_byte_alone)
{
        // sync and length in a read, the payload in the next one
        unsigned char head[] = {sync_byte, 1};
        unsigned char payload[] = {'z'};
        state = STATE_IDLE;
        handled_count = 0;
        parse_rx_data(head, sizeof(head), handle_pkt_mock);
        ASSERT_EQ(STATE_GET_PAYLOAD, state);
        parse_rx_data(payload, sizeof(payload), handle_pkt_mock);
        ASSERT_EQ(1, handled_count);
        ASSERT_EQ('z', handled[0][0]);
}


// for coverage
TEST(parse_rx_data, case_default_coverage)
{
        state = (state_t) 42; // unkown state
        unsigned char rx_buff[1];
        rx_buff[0] = sync_byte;

        parse_rx_data(rx_buff, 1, NULL);
        // got out and read rx_byte
        ASSERT_EQ(STATE_WAIT_LEN, state);
}




static int open_ret = -1;
int open(const char *pathname, int flags)
{
        return open_ret;
};

static int tcflush_ret = -1;
int tcflush(int fd, int queue_selector)
{
        return tcflush_ret;
}

static int tcgetattr_ret = 1;
int tcgetattr(int fd, struct termios *termios_p)
{
        return tcgetattr_ret;
}

void cfmakeraw(struct termios *termios_p);
static int cfsetspeed_ret = 1;
int cfsetspeed(struct termios *termios_p, speed_t speed)
{
        return cfsetspeed_ret;

}

static int tcsetattr_ret = -1;
int tcsetattr(int fd, int optional_actions, const struct termios *termios_p)
{
        return tcsetattr_ret;
}


TEST(configure_tty, all_error_cases)
{
        int ret;
        // error on open
        ret = configure_tty("invalid_file_path");
        ASSERT_EQ(-1, ret);


        open_ret = 42;
        // error on tcflush
        ret = configure_tty("utils/dummy_tty_for_tests");
        ASSERT_EQ(-2, ret);

        tcflush_ret = 0;
        // error on tcgetattr
        ret = configure_tty("utils/dummy_tty_for_tests");
        ASSERT_EQ(-3, ret);

        tcgetattr_ret = 0;
        // error on cfsetspeed
        ret = configure_tty("utils/dummy_tty_for_tests");
        ASSERT_EQ(-4, ret);

        cfsetspeed_ret = 0;
        // error on tcsetattr_ret
        ret = configure_tty("utils/dummy_tty_for_tests");
        ASSERT_EQ(-5, ret);

        tcsetattr_ret = 0;
        // configured: the file descriptor (of the real open: the open mock
        // above doesn't have its variadic signature)
        ret = configure_tty("utils/dummy_tty_for_tests");
        ASSERT_GE(ret, 0);
        close(ret);
}



