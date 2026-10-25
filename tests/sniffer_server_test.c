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

#include <errno.h>
#include <time.h>
#include <unistd.h>
#include <sys/socket.h>
#include <arpa/inet.h>
#include <netinet/in.h>

#include <sys/syscall.h>

#include "sniffer_server.c"

#define TEST_PORT 30123


/*
 * System calls failing on demand: the wrappers call the system call
 * directly, the tests use them too (connect_client)
 */
static int fail_socket = 0, fail_setsockopt = 0, fail_listen = 0,
           fail_accept = 0;

int socket(int domain, int type, int protocol)
{
        if (fail_socket) {
                errno = EMFILE;
                return -1;
        }
        return (int)syscall(SYS_socket, domain, type, protocol);
}

int setsockopt(int fd, int level, int name, const void *value, socklen_t len)
{
        if (fail_setsockopt && level == SOL_SOCKET && name == SO_REUSEADDR) {
                errno = EINVAL;
                return -1;
        }
        return (int)syscall(SYS_setsockopt, fd, level, name, value, len);
}

int listen(int fd, int backlog)
{
        if (fail_listen) {
                errno = EADDRINUSE;
                return -1;
        }
        return (int)syscall(SYS_listen, fd, backlog);
}

int accept(int fd, struct sockaddr *addr, socklen_t *len)
{
        if (fail_accept) {
                fail_accept = 0;  // once
                errno = ECONNABORTED;
                return -1;
        }
        return (int)syscall(SYS_accept, fd, addr, len);
}


static int connect_client(void)
{
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(TEST_PORT);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int fd = socket(PF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr))) {
        close(fd);
        return -1;
    }
    return fd;
}


/* Connect once the server accepts again (after a client left) */
static int connect_client_retry(void)
{
    for (int i = 0; i < 50; i++) {
        int fd = connect_client();
        if (fd >= 0)
            return fd;
        usleep(50000);
    }
    return -1;
}


/* Packet received by a client, with a timeout */
static ssize_t recv_packet(int fd, uint8_t *buf, size_t len)
{
    struct timeval timeout = {2, 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
    return recv(fd, buf, len, 0);
}


/* Wait for the server thread to register its client */
static void wait_connected(void)
{
    for (int i = 0; i < 50 && sniffer_state.connect_fd < 0; i++)
        usleep(20000);
}


class sniffer_server : public ::testing::Test {
    protected:
        void SetUp() override
        {
            sniffer_port = TEST_PORT;
            ASSERT_EQ(0, sniffer_server_start());
        }
        void TearDown() override
        {
            sniffer_server_stop();
        }
};


TEST_F(sniffer_server, no_client)
{
    const uint8_t pkt[] = "EX\2packet";
    ASSERT_EQ(0u, sniffer_server_send_packet(pkt, sizeof(pkt)));
}


TEST_F(sniffer_server, exclusive_connection)
{
    const uint8_t pkt[] = "EX\2packet";
    uint8_t buf[64];

    int first = connect_client();
    ASSERT_GE(first, 0);
    wait_connected();

    // Refused while a client is connected
    errno = 0;
    ASSERT_EQ(-1, connect_client());
    ASSERT_EQ(ECONNREFUSED, errno);

    // What the client sends is discarded, it stays connected
    ASSERT_EQ(4, send(first, "junk", 4, 0));
    ASSERT_EQ(sizeof(pkt), sniffer_server_send_packet(pkt, sizeof(pkt)));
    ASSERT_EQ((ssize_t)sizeof(pkt), recv_packet(first, buf, sizeof(buf)));
    ASSERT_EQ(0, memcmp(pkt, buf, sizeof(pkt)));

    // Accepted again once the client left
    close(first);
    int second = connect_client_retry();
    ASSERT_GE(second, 0);
    wait_connected();
    ASSERT_EQ(sizeof(pkt), sniffer_server_send_packet(pkt, sizeof(pkt)));
    ASSERT_EQ((ssize_t)sizeof(pkt), recv_packet(second, buf, sizeof(buf)));
    close(second);
}


TEST_F(sniffer_server, client_gone_while_sending)
{
    const uint8_t pkt[] = "EX\2packet";

    int client = connect_client();
    ASSERT_GE(client, 0);
    wait_connected();
    // Reset by the client: the next sends fail and free the connection
    struct linger reset = {1, 0};
    setsockopt(client, SOL_SOCKET, SO_LINGER, &reset, sizeof(reset));
    close(client);
    usleep(100000);
    for (int i = 0; i < 3; i++)
        sniffer_server_send_packet(pkt, sizeof(pkt));

    client = connect_client_retry();
    ASSERT_GE(client, 0);
    close(client);
}


TEST(sniffer_server_start, port_in_use)
{
    sniffer_port = TEST_PORT;
    int fd = create_server_socket();
    ASSERT_GE(fd, 0);
    ASSERT_EQ(1, sniffer_server_start());
    close(fd);
    // Not started: stop does nothing
    sniffer_server_stop();
}


TEST_F(sniffer_server, slow_client)
{
    uint8_t pkt[120];
    memset(pkt, 'x', sizeof(pkt));
    memcpy(pkt, "EX\2", 3);

    int client = connect_client();
    ASSERT_GE(client, 0);
    wait_connected();
    int small = 4096;
    setsockopt(sniffer_state.connect_fd, SOL_SOCKET, SO_SNDBUF, &small,
            sizeof(small));

    // The client doesn't read: the sends don't block, packets are dropped
    // or the client is disconnected when one would be cut
    size_t sent = 0;
    struct timespec start, end;
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (int i = 0; i < 20000; i++)
        sent += sniffer_server_send_packet(pkt, sizeof(pkt));
    clock_gettime(CLOCK_MONOTONIC, &end);
    ASSERT_LT(end.tv_sec - start.tv_sec, 2);
    ASSERT_LT(sent, 20000 * sizeof(pkt));
    ASSERT_GT(sent, 0u);

    // What the client gets is whole packets only
    uint8_t buf[sizeof(pkt)];
    size_t received = 0;
    for (;;) {
        size_t got = 0;
        while (got < sizeof(buf)) {
            ssize_t ret = recv_packet(client, buf + got, sizeof(buf) - got);
            if (ret <= 0)
                break;
            got += ret;
        }
        if (got < sizeof(buf)) {
            ASSERT_EQ(0u, got);
            break;
        }
        ASSERT_EQ(0, memcmp(pkt, buf, sizeof(pkt)));
        received += got;
        if (received == sent)
            break;
    }
    ASSERT_EQ(sent, received);
    close(client);
}


TEST_F(sniffer_server, stop_with_a_client)
{
        int client = connect_client();
        ASSERT_GE(client, 0);
        wait_connected();
        sniffer_server_stop();
        ASSERT_EQ(-1, sniffer_state.connect_fd);
        // the client sees the end of the connection
        uint8_t buf[8];
        ASSERT_EQ(0, recv_packet(client, buf, sizeof(buf)));
        close(client);
        // TearDown stops it again: nothing to do
}


TEST_F(sniffer_server, packets_dropped_while_full)
{
        // 1 byte packets are never cut: the full socket buffer drops them
        const uint8_t pkt[1] = {'E'};
        int client = connect_client();
        ASSERT_GE(client, 0);
        wait_connected();
        int small = 4096;
        setsockopt(sniffer_state.connect_fd, SOL_SOCKET, SO_SNDBUF, &small,
                sizeof(small));
        for (int i = 0; i < 1000000 && sniffer_state.dropped == 0; i++)
                sniffer_server_send_packet(pkt, sizeof(pkt));
        ASSERT_GT(sniffer_state.dropped, 0u);
        ASSERT_EQ(0u, sniffer_server_send_packet(pkt, sizeof(pkt)));
        // the drops are logged when the client leaves
        close(client);
        int next = connect_client_retry();
        ASSERT_GE(next, 0);
        close(next);
}


TEST(sniffer_server_socket, creation_errors)
{
        sniffer_port = TEST_PORT;
        fail_socket = 1;
        ASSERT_EQ(-1, create_server_socket());
        fail_socket = 0;

        fail_setsockopt = 1;
        ASSERT_EQ(-1, create_server_socket());
        fail_setsockopt = 0;

        fail_listen = 1;
        ASSERT_EQ(-1, create_server_socket());
        ASSERT_EQ(1, sniffer_server_start());
        fail_listen = 0;
}


TEST_F(sniffer_server, accept_error_then_client)
{
        // a failed accept: the connection stays in the listen queue, the
        // next accept of the server thread takes it
        fail_accept = 1;
        int client = connect_client();
        ASSERT_GE(client, 0);
        wait_connected();
        ASSERT_GE(sniffer_state.connect_fd, 0);
        ASSERT_EQ(0, fail_accept);
        close(client);
}


TEST_F(sniffer_server, server_socket_created_again_after_failure)
{
        // the client leaves while the server socket can't be created: the
        // thread retries a second later
        int client = connect_client();
        ASSERT_GE(client, 0);
        wait_connected();
        fail_socket = 1;
        close(client);
        usleep(300000);
        fail_socket = 0;
        client = connect_client_retry();
        ASSERT_GE(client, 0);
        close(client);
}
