// capture LIMIT SHELL -c SCRIPT. The workspace owns the entire process group.
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <inttypes.h>
#include <poll.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

static size_t min(size_t a, size_t b) { return a < b ? a : b; }

static void send_bytes(const char *data, size_t size) {
    if (fwrite(data, 1, size, stdout) != size || fflush(stdout))
        exit(1);
}

static int capture(char **argv, size_t limit) {
    size_t keep = limit / 2, preview = limit - keep;
    size_t capacity = 131072;
    char *buffer = malloc(capacity);
    if (!buffer)
        exit(1);
    int fds[2];
    if (pipe(fds))
        exit(1);

    extern char **environ;
    pid_t pid;
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions) ||
        posix_spawn_file_actions_addclose(&actions, fds[0]) ||
        posix_spawn_file_actions_adddup2(&actions, fds[1], 1) ||
        posix_spawn_file_actions_adddup2(&actions, fds[1], 2) ||
        posix_spawn_file_actions_addclose(&actions, fds[1]))
        exit(1);
    int error = posix_spawnp(&pid, argv[0], &actions, NULL, argv, environ);
    if (error) {
        fprintf(stderr, "spawn shell: %s\n", strerror(error));
        exit(1);
    }
    posix_spawn_file_actions_destroy(&actions);
    close(fds[1]);

    uint64_t total = 0;
    size_t used = 0, sent = 0;
    int status, remaining = -1;
    struct pollfd out = {.fd = fds[0], .events = POLLIN};
    while (remaining != 0) {
        if (remaining < 0) {
            pid_t done = waitpid(pid, &status, WNOHANG);
            if (done < 0)
                exit(1);
            if (done) {
                if (ioctl(out.fd, FIONREAD, &remaining) || remaining < 0)
                    exit(1);
                continue;
            }
            int ready = poll(&out, 1, 50);
            if (ready < 0)
                exit(1);
            if (!ready)
                continue;
        }
        if (used == capacity && capacity < limit) {
            capacity += min(capacity, limit - capacity);
            buffer = realloc(buffer, capacity);
            if (!buffer)
                exit(1);
        } else if (used == capacity) {
            // Move the tail at most once per half-buffer of new input.
            memmove(buffer, buffer + used - keep, keep);
            used = keep;
        }
        size_t count = min(capacity - used, 65536);
        if (remaining > 0)
            count = min(count, (size_t)remaining);
        ssize_t n = read(out.fd, buffer + used, count);
        if (n < 0)
            exit(1);
        if (!n) {
            if (waitpid(pid, &status, 0) != pid)
                exit(1);
            break;
        }
        if (remaining > 0)
            remaining -= (int)n;
        if (sent < preview) {
            size_t head = min(preview - sent, (size_t)n);
            send_bytes(buffer + used, head);
            sent += head;
        }
        used += (size_t)n;
        total += (uint64_t)n;
    }
    close(out.fd);
    size_t tail = total - sent < keep ? (size_t)(total - sent) : keep;
    send_bytes(buffer + used - tail, tail);
    free(buffer);
    int code = WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
    return fprintf(stderr, "%" PRIu64 " %d\n", total, code) < 0 || fflush(stderr);
}

int main(int argc, char **argv) {
    if (argc < 3 || !*argv[1] || argv[1][0] == '-')
        return 1;
    char *end;
    errno = 0;
    uintmax_t limit = strtoumax(argv[1], &end, 10);
    if (errno || *end || limit > SIZE_MAX)
        return 1;
    return capture(argv + 2, limit);
}
