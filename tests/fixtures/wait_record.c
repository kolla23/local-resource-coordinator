// The wait recorder of an e2e row (#391, `the_wait_recorder` in tests/e2e.rs): preloaded
// into fairq, it writes the wait calls of the thread that binds a Unix socket.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// Looked up once per call name: dlsym takes a lock that a forked child could find held.
#define REAL(name)                                                             \
    ({                                                                         \
        static __typeof__(&name) real;                                         \
        if (!real) real = (__typeof__(&name))dlsym(RTLD_NEXT, #name);          \
        real;                                                                  \
    })

// Per thread: 0 before it binds a Unix socket, 1 until it takes a connection, 2 until its next
// accept4 (the connection has its thread by then), 3 after.
static __thread int window;
static __thread long slept_before;
static __thread long waited;

static void note(const char *what, const char *call, const char *unit, long n) {
    const char *path = getenv("FAIRQ_TEST_WAIT_RECORD");
    int fd = path ? open(path, O_WRONLY | O_APPEND | O_CREAT, 0600) : -1;
    char line[160];
    int size = snprintf(line, sizeof line, "pid=%d %s %s %s=%ld\n", getpid(), what, call, unit, n);
    if (fd >= 0 && write(fd, line, size) < 0) {
        // The row fails on a line that is not there: the last line counts the waits.
    }
    if (fd >= 0) close(fd);
}

static void waits(const char *call, long ms) {
    if (window != 1 && window != 2) return;
    waited++;
    note("WAIT", call, "ms", ms);
}

// A sleep before the bind is added up, so the bind's line shows that the recorder sees sleeps.
static void sleeps(const char *call, long ms) {
    if (window == 0) slept_before += ms;
    waits(call, ms);
}

// A socket keeps its own limit for reads or writes: a call that can wait that long is a wait.
static void on_socket(const char *call, int fd, int side, int flags) {
    struct timeval limit = {0, 0};
    socklen_t size = sizeof limit;
    if (window != 1 && window != 2) return;
    if ((flags & MSG_DONTWAIT) || (fcntl(fd, F_GETFL) & O_NONBLOCK)) return;
    if (getsockopt(fd, SOL_SOCKET, side, &limit, &size) != 0) return;
    long ms = limit.tv_sec * 1000 + limit.tv_usec / 1000;
    if (ms != 0) waits(call, ms);
}

static long ms_of(const struct timespec *t) {
    return t ? t->tv_sec * 1000 + t->tv_nsec / 1000000 : 0;
}

int bind(int fd, const struct sockaddr *addr, socklen_t len) {
    int rc = REAL(bind)(fd, addr, len);
    if (rc == 0 && addr && addr->sa_family == AF_UNIX && window == 0) {
        window = 1;
        note("startup-begins", "slept-before", "ms", slept_before);
    }
    return rc;
}

int accept4(int fd, struct sockaddr *addr, socklen_t *len, int flags) {
    if (window == 2) {
        window = 3;
        note("startup-ends", "accept4", "waits", waited);
    }
    on_socket("accept4", fd, SO_RCVTIMEO, 0);
    int rc = REAL(accept4)(fd, addr, len, flags);
    if (rc >= 0 && window == 1) window = 2;
    return rc;
}

int clock_nanosleep(clockid_t clock, int flags, const struct timespec *req, struct timespec *rem) {
    sleeps("clock_nanosleep", flags ? 0 : ms_of(req));
    return REAL(clock_nanosleep)(clock, flags, req, rem);
}

int nanosleep(const struct timespec *req, struct timespec *rem) {
    sleeps("nanosleep", ms_of(req));
    return REAL(nanosleep)(req, rem);
}

unsigned int sleep(unsigned int seconds) {
    sleeps("sleep", seconds * 1000L);
    return REAL(sleep)(seconds);
}

int usleep(useconds_t usec) {
    sleeps("usleep", usec / 1000);
    return REAL(usleep)(usec);
}

int pthread_join(pthread_t thread, void **value) {
    waits("pthread_join", 0);
    return REAL(pthread_join)(thread, value);
}

int poll(struct pollfd *fds, nfds_t count, int timeout) {
    if (timeout != 0) waits("poll", timeout);
    return REAL(poll)(fds, count, timeout);
}

pid_t waitpid(pid_t pid, int *status, int options) {
    if (!(options & WNOHANG)) waits("waitpid", 0);
    return REAL(waitpid)(pid, status, options);
}

int waitid(idtype_t type, id_t id, siginfo_t *info, int options) {
    if (!(options & WNOHANG)) waits("waitid", 0);
    return REAL(waitid)(type, id, info, options);
}

#define ON_SOCKET(type, name, side, flags, takes, gives)                       \
    type name takes {                                                          \
        on_socket(#name, fd, side, flags);                                     \
        return REAL(name) gives;                                               \
    }
ON_SOCKET(ssize_t, read, SO_RCVTIMEO, 0, (int fd, void *to, size_t size), (fd, to, size))
ON_SOCKET(ssize_t, recv, SO_RCVTIMEO, how, (int fd, void *to, size_t size, int how),
          (fd, to, size, how))
ON_SOCKET(ssize_t, recvmsg, SO_RCVTIMEO, how, (int fd, struct msghdr *to, int how), (fd, to, how))
ON_SOCKET(ssize_t, write, SO_SNDTIMEO, 0, (int fd, const void *of, size_t size), (fd, of, size))
ON_SOCKET(ssize_t, writev, SO_SNDTIMEO, 0, (int fd, const struct iovec *of, int count),
          (fd, of, count))
ON_SOCKET(ssize_t, send, SO_SNDTIMEO, how, (int fd, const void *of, size_t size, int how),
          (fd, of, size, how))
ON_SOCKET(ssize_t, sendmsg, SO_SNDTIMEO, how, (int fd, const struct msghdr *of, int how),
          (fd, of, how))
ON_SOCKET(int, connect, SO_SNDTIMEO, 0, (int fd, const struct sockaddr *to, socklen_t size),
          (fd, to, size))

// Rust's timed waits (a channel, a condition, a parked thread) are futex calls with a limit.
long syscall(long number, ...) {
    va_list args;
    va_start(args, number);
    long a = va_arg(args, long), b = va_arg(args, long), c = va_arg(args, long);
    long d = va_arg(args, long), e = va_arg(args, long), f = va_arg(args, long);
    va_end(args);
    long op = b & FUTEX_CMD_MASK;
    if (number == SYS_futex && (op == FUTEX_WAIT || op == FUTEX_WAIT_BITSET) && d) {
        waits("futex-with-a-limit", 0);
    }
    return REAL(syscall)(number, a, b, c, d, e, f);
}
