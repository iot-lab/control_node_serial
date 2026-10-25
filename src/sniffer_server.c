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
#include <poll.h>
#include <sys/socket.h>
#include <string.h>
#include <arpa/inet.h>
#include <pthread.h>

#include "sniffer_server.h"
#include "common.h"


#define SNIFFER_PORT 30000
// Period of the check of the 'running' flag by the server thread
#define POLL_TIMEOUT_MS 100

/*
 * One client at a time, as the serial redirection: while a client is
 * connected, the server socket is closed and the other connections are
 * refused. It is opened again when the client disconnects.
 */
static struct {
    pthread_t thread;
    volatile int running;
    int socket_fd;
    // Connected client, -1 without. Protected by 'lock': the packets are
    // sent by the measures thread.
    int connect_fd;
    // Packets dropped for the connected client (its buffer was full)
    unsigned long dropped;
    pthread_mutex_t lock;
} sniffer_state = {0, 0, -1, -1, 0, PTHREAD_MUTEX_INITIALIZER};

// Variable for the tests
static uint16_t sniffer_port = SNIFFER_PORT;

static void *sniffer_thread(void *attr);
static int create_server_socket(void);


int sniffer_server_start()
{
    // Created here: a port already in use is reported at start
    int socket_fd = create_server_socket();
    if (-1 == socket_fd)
        return 1;
    sniffer_state.socket_fd = socket_fd;
    sniffer_state.connect_fd = -1;
    sniffer_state.running = 1;
    if (pthread_create(&sniffer_state.thread, NULL, sniffer_thread, NULL)) {
        sniffer_state.running = 0;
        close(socket_fd);
        sniffer_state.socket_fd = -1;
        return 1;
    }
    return 0;
}


void sniffer_server_stop()
{
    if (!sniffer_state.running)
        return;
    sniffer_state.running = 0;
    pthread_join(sniffer_state.thread, NULL);
    if (sniffer_state.socket_fd >= 0)
        close(sniffer_state.socket_fd);
    sniffer_state.socket_fd = -1;
    pthread_mutex_lock(&sniffer_state.lock);
    if (sniffer_state.connect_fd >= 0)
        close(sniffer_state.connect_fd);
    sniffer_state.connect_fd = -1;
    pthread_mutex_unlock(&sniffer_state.lock);
}


static int create_server_socket()
{
    struct sockaddr_in s_addr;
    memset(&s_addr, 0, sizeof(s_addr));

    int s_fd = socket(PF_INET, SOCK_STREAM, IPPROTO_TCP);
    int on = 1;

    if (-1 == s_fd) {
        PRINT_ERROR("cannot create socket\n");
        goto cleanup;
    }

    if (-1 == setsockopt(s_fd, SOL_SOCKET, SO_REUSEADDR, (char *)&on,
                sizeof(on))) {
        PRINT_ERROR("setsockopt failed");
        goto cleanup;
    }

    s_addr.sin_family      = AF_INET;
    s_addr.sin_port        = htons(sniffer_port);
    s_addr.sin_addr.s_addr = htonl(INADDR_ANY);

    if (-1 == bind(s_fd, (struct sockaddr *)&s_addr, sizeof(s_addr))) {
        PRINT_ERROR("error bind failed\n");
        goto cleanup;
    }

    if (-1 == listen(s_fd, SOMAXCONN)) {
        PRINT_ERROR("error listen failed\n");
        goto cleanup;
    }
    return s_fd;

cleanup:
    if (s_fd >= 0)
        close(s_fd);
    return -1;
}


/* Wait until fd is readable or the server is stopped. Returns 1 when
 * readable, 0 when stopped, -1 on error. */
static int wait_readable(int fd)
{
    struct pollfd pfd = {fd, POLLIN, 0};
    while (sniffer_state.running) {
        int ret = poll(&pfd, 1, POLL_TIMEOUT_MS);
        if (ret > 0)
            return 1;
        if (ret < 0 && errno != EINTR)
            return -1;
    }
    return 0;
}


/* Accept one client, then close the server socket. */
static int accept_client(void)
{
    if (sniffer_state.socket_fd < 0) {
        sniffer_state.socket_fd = create_server_socket();
        if (sniffer_state.socket_fd < 0) {
            sleep(1);
            return -1;
        }
    }
    if (wait_readable(sniffer_state.socket_fd) != 1)
        return -1;
    int fd = accept(sniffer_state.socket_fd, NULL, NULL);
    if (fd < 0) {
        PRINT_ERROR("error accept failed\n");
        return -1;
    }
    // The next connections are refused until this client leaves
    close(sniffer_state.socket_fd);
    sniffer_state.socket_fd = -1;
    return fd;
}


/* Wait for the client to disconnect. What it sends is discarded. */
static void wait_client_closed(int fd)
{
    char buf[256];
    while (wait_readable(fd) == 1) {
        ssize_t ret = recv(fd, buf, sizeof(buf), 0);
        if (ret == 0 || (ret < 0 && errno != EINTR && errno != EAGAIN))
            return;
    }
}


static void *sniffer_thread(void *attr)
{
    (void)attr;
    while (sniffer_state.running) {
        int fd = accept_client();
        if (fd < 0)
            continue;

        pthread_mutex_lock(&sniffer_state.lock);
        sniffer_state.connect_fd = fd;
        sniffer_state.dropped = 0;
        pthread_mutex_unlock(&sniffer_state.lock);

        wait_client_closed(fd);

        pthread_mutex_lock(&sniffer_state.lock);
        close(fd);
        sniffer_state.connect_fd = -1;
        if (sniffer_state.dropped)
            PRINT_ERROR("sniffer: %lu packets dropped, client too slow\n",
                    sniffer_state.dropped);
        pthread_mutex_unlock(&sniffer_state.lock);
    }
    return NULL;
}


/*
 * Called by the measures thread: never blocks, a client that doesn't read
 * must not delay the measures. A packet that doesn't fit in the socket
 * buffer is dropped for the client. A packet sent in part would cut the
 * ZEP stream: the client is disconnected instead.
 */
size_t sniffer_server_send_packet(const uint8_t *data, size_t len)
{
    ssize_t ret = 0;

    pthread_mutex_lock(&sniffer_state.lock);
    if (sniffer_state.connect_fd >= 0) {
        ret = send(sniffer_state.connect_fd, data, len,
                MSG_NOSIGNAL | MSG_DONTWAIT);
        if (ret == -1 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            sniffer_state.dropped++;
            ret = 0;
        } else if (ret == -1 || (size_t)ret != len) {
            // Closed by the client, or packet cut: the server thread sees
            // the end of the connection and opens the server socket again
            if (ret != -1)
                PRINT_ERROR("sniffer: client too slow, disconnected\n");
            shutdown(sniffer_state.connect_fd, SHUT_RDWR);
            ret = 0;
        }
    }
    pthread_mutex_unlock(&sniffer_state.lock);
    return (size_t)ret;
}
