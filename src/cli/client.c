// Keep AppKit, GPUI and Swift out of the process that reads a dashboard snapshot.
#include <errno.h>
#include <libproc.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

static size_t request(char *buf, size_t capacity, char **args) {
    const char *cmd = "status";
    if (*args && strncmp(*args, "--", 2)) {
        cmd = *args++;
        if (strcmp(cmd, "top") && strcmp(cmd, "status")) return 0;
    }
    size_t used = 0;
    for (const char *arg = cmd; arg; arg = *args++) {
        if (!strcmp(arg, "--fresh") || !strcmp(arg, "--since") ||
            !strcmp(arg, "--help") || !strcmp(arg, "--version")) return 0;
        // Leave strings needing JSON escaping to serde in the full executable.
        for (const char *p = arg; *p; p++) {
            if ((unsigned char)*p < 32 || *p == '"' || *p == '\\') return 0;
        }
        int n = snprintf(buf + used, capacity - used, "%c\"%s\"", used ? ',' : '[', arg);
        if (n < 0 || (size_t)n >= capacity - used) return 0;
        used += n;
    }
    buf[used++] = ']';
    return used;
}

static int query(int fd, char *buf, size_t len, size_t capacity) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    size_t cap = sizeof(addr.sun_path);
    size_t n = confstr(_CS_DARWIN_USER_TEMP_DIR, addr.sun_path, cap);
    struct timeval timeout = {.tv_usec = 30000};
    uid_t uid;
    gid_t gid;
    int yes = 1;
    if (n < 2 || n > cap || addr.sun_path[n - 2] != '/' ||
        strlcat(addr.sun_path, "local.raster.monitor.sock", cap) >= cap ||
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &yes, sizeof yes) ||
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) ||
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof timeout) ||
        connect(fd, (struct sockaddr *)&addr, sizeof addr) ||
        getpeereid(fd, &uid, &gid) || uid != geteuid() ||
        write(fd, buf, len) != (ssize_t)len || shutdown(fd, SHUT_WR)) return -1;

    // Large or incomplete replies go through the full client. Never emit a partial frame.
    size_t used = 0;
    for (;;) {
        if (used == capacity) return -1;
        ssize_t got = read(fd, buf + used, capacity - used);
        if (got < 0) return -1;
        if (!got) break;
        used += (size_t)got;
    }
    if (used < 2 || buf[0] != '0' || buf[used - 1] != '\n') return -1;
    signal(SIGPIPE, SIG_IGN);
    for (size_t pos = 1; pos < used;) {
        ssize_t sent = write(STDOUT_FILENO, buf + pos, used - pos);
        if (sent < 0 && errno == EINTR) continue;
        if (sent <= 0) return sent < 0 && errno == EPIPE ? 0 : 1;
        pos += (size_t)sent;
    }
    return 0;
}

int main(int argc, char **argv) {
    char buf[65536];
    size_t len = argc ? request(buf, sizeof buf, argv + 1) : 0;
    if (len) {
        int fd = socket(AF_UNIX, SOCK_STREAM, 0);
        if (fd >= 0) {
            int code = query(fd, buf, len, sizeof buf);
            if (code >= 0) return code;
            close(fd);
        }
    }
    // Resolve the signed sibling even when invoked through a symlink or a custom PATH.
    char path[PROC_PIDPATHINFO_MAXSIZE];
    if (proc_pidpath(getpid(), path, sizeof path) > 0) {
        char *base = strrchr(path, '/');
        if (base && !strcmp(base, "/raster-cli")) {
            memcpy(base, "/Raster", sizeof "/Raster");
            argv[0] = "raster";
            execv(path, argv);
        }
    }
    perror("raster: cannot launch Raster");
    return 1;
}
