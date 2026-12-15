/* LD_PRELOAD shim: log any Authorization: Bearer token written to a socket. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <unistd.h>
#include <string.h>
#include <stdlib.h>
#include <fcntl.h>
#include <ctype.h>
#include <time.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/uio.h>

static ssize_t (*real_write)(int, const void *, size_t);
static ssize_t (*real_send)(int, const void *, size_t, int);

#define LOG "/home/manasd/.cache/deepai-transport/captured_keys.log"
#define MAXTOK 256

static const char *log_path(void) {
    const char *p = getenv("DEEPAI_CAPKEY_LOG");
    return (p && *p) ? p : LOG;
}

static char last[MAXTOK];

static int tokchar(int c) {
    return isalnum(c) || c == '.' || c == '_' || c == '-' || c == '~' || c == '+' || c == '/' || c == '=' || c == ':';
}

static void scan(const char *buf, size_t n) {
    const char *p = buf, *end = buf + n;
    while ((p = memmem(p, (size_t)(end - p), "earer ", 6))) {
        const char *t = p + 6;
        size_t len = 0;
        while (t + len < end && len < MAXTOK - 1 && tokchar((unsigned char)t[len])) len++;
        if (len >= 16) {
            char tok[MAXTOK];
            memcpy(tok, t, len);
            tok[len] = 0;
            if (strcmp(tok, last) != 0) {
                int fd = open(log_path(), O_WRONLY | O_CREAT | O_APPEND, 0600);
                if (fd >= 0) {
                    char line[MAXTOK + 64];
                    int k = snprintf(line, sizeof line, "%ld %s\n", (long)time(NULL), tok);
                    if (k > 0) { ssize_t w = write(fd, line, (size_t)k); (void)w; }
                    close(fd);
                }
                strncpy(last, tok, MAXTOK - 1);
                last[MAXTOK - 1] = 0;
            }
        }
        p += 6;
    }
}

ssize_t write(int fd, const void *buf, size_t n) {
    if (!real_write) real_write = dlsym(RTLD_NEXT, "write");
    if (n > 8 && n < 200000) scan((const char *)buf, n);
    return real_write(fd, buf, n);
}

ssize_t send(int fd, const void *buf, size_t n, int flags) {
    if (!real_send) real_send = dlsym(RTLD_NEXT, "send");
    if (n > 8 && n < 200000) scan((const char *)buf, n);
    return real_send(fd, buf, n, flags);
}

ssize_t sendto(int fd, const void *buf, size_t n, int flags,
               const struct sockaddr *addr, socklen_t alen) {
    static ssize_t (*real)(int, const void *, size_t, int, const struct sockaddr *, socklen_t);
    if (!real) real = dlsym(RTLD_NEXT, "sendto");
    if (n > 8 && n < 200000) scan((const char *)buf, n);
    return real(fd, buf, n, flags, addr, alen);
}

ssize_t sendmsg(int fd, const struct msghdr *msg, int flags) {
    static ssize_t (*real)(int, const struct msghdr *, int);
    if (!real) real = dlsym(RTLD_NEXT, "sendmsg");
    if (msg) {
        for (size_t i = 0; i < msg->msg_iovlen; i++)
            if (msg->msg_iov[i].iov_len > 8 && msg->msg_iov[i].iov_len < 200000)
                scan((const char *)msg->msg_iov[i].iov_base, msg->msg_iov[i].iov_len);
    }
    return real(fd, msg, flags);
}

ssize_t writev(int fd, const struct iovec *iov, int n) {
    static ssize_t (*real)(int, const struct iovec *, int);
    if (!real) real = dlsym(RTLD_NEXT, "writev");
    for (int i = 0; i < n; i++)
        if (iov[i].iov_len > 8 && iov[i].iov_len < 200000)
            scan((const char *)iov[i].iov_base, iov[i].iov_len);
    return real(fd, iov, n);
}
