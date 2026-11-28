#include <errno.h>
#include <poll.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <time.h>

struct receiver_metrics {
    uint64_t bytes;
    double first;
    double maximum_gap;
    uint64_t stalls;
};

static double seconds(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (double)now.tv_sec + (double)now.tv_nsec / 1e9;
}

static ssize_t receive_ready(int fd, void *bytes, size_t size, int timeout_ms) {
    struct pollfd event = { .fd = fd, .events = POLLIN };
    double deadline = seconds() + (double)timeout_ms / 1000;
    for (;;) {
        ssize_t count = recv(fd, bytes, size, 0);
        if (count >= 0)
            return count;
        if (errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR)
            return -1;
        double remaining_ms = (deadline - seconds()) * 1000;
        if (remaining_ms <= 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        int ready = poll(&event, 1, (int)remaining_ms + 1);
        if (ready == 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        if (ready < 0 && errno != EINTR)
            return -1;
    }
}

int receive_exact(int socket_fd, int artifact_fd, size_t length, uint64_t wanted, size_t capacity,
                  int timeout_ms, struct receiver_metrics *metrics) {
    if (!length || !capacity)
        return EINVAL;
    double start = seconds();
    const unsigned char *expected = mmap(NULL, length, PROT_READ, MAP_PRIVATE, artifact_fd, 0);
    if (expected == MAP_FAILED)
        return errno;
    unsigned char *buffer = malloc(capacity);
    if (!buffer) {
        munmap((void *)expected, length);
        return ENOMEM;
    }

    int status = 0;
    bool exact = true;
    size_t offset = 0;
    double last = start;
    for (;;) {
        ssize_t count = receive_ready(socket_fd, buffer, capacity, timeout_ms);
        double now = seconds();
        if (count <= 0) {
            if (count < 0)
                status = errno;
            break;
        }
        if (metrics->bytes == 0)
            metrics->first = now - start;
        double gap = now - last;
        if (gap >= 1)
            ++metrics->stalls;
        if (gap > metrics->maximum_gap)
            metrics->maximum_gap = gap;
        last = now;
        size_t remaining = (size_t)count;
        if (remaining > wanted - metrics->bytes) {
            status = EMSGSIZE;
            break;
        }
        metrics->bytes += remaining;
        const unsigned char *received = buffer;
        while (remaining) {
            size_t span = length - offset;
            if (span > remaining)
                span = remaining;
            if (VERIFY_BYTES && memcmp(received, expected + offset, span) != 0)
                exact = false;
            remaining -= span;
            received += span;
            offset += span;
            if (offset == length)
                offset = 0;
        }
    }
    if (!status && (metrics->bytes != wanted || !exact))
        status = EBADMSG;
    free(buffer);
    munmap((void *)expected, length);
    return status;
}
