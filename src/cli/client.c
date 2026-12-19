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
    // Unix arguments cannot contain NUL. Send them verbatim, including empty strings.
    size_t used = 0;
    for (const char *arg = cmd; arg; arg = *args++) {
        if (!strcmp(arg, "--fresh") || !strcmp(arg, "--help") || !strcmp(arg, "--version")) return 0;
        size_t n = strlen(arg) + 1;
        if (n > capacity - used) return 0;
        memcpy(buf + used, arg, n);
        used += n;
    }
    return used;
}

static int connect_dashboard(int fd, struct timeval timeout) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    size_t cap = sizeof(addr.sun_path);
    size_t n = confstr(_CS_DARWIN_USER_TEMP_DIR, addr.sun_path, cap);
    uid_t uid;
    gid_t gid;
    int yes = 1;
    if (n < 2 || n > cap || addr.sun_path[n - 2] != '/' ||
        strlcat(addr.sun_path, "local.raster.monitor.sock", cap) >= cap ||
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &yes, sizeof yes) ||
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) ||
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof timeout) ||
        connect(fd, (struct sockaddr *)&addr, sizeof addr) ||
        getpeereid(fd, &uid, &gid) || uid != geteuid()) return -1;
    return 0;
}

static int send_all(int fd, const char *buf, size_t len) {
    while (len) {
        ssize_t sent = write(fd, buf, len);
        if (sent < 0 && errno == EINTR) continue;
        if (sent <= 0) return -1;
        buf += sent;
        len -= (size_t)sent;
    }
    return 0;
}

static int query(int fd, char *buf, size_t len, size_t capacity) {
    if (connect_dashboard(fd, (struct timeval){.tv_usec = 30000}) ||
        send_all(fd, buf, len) || shutdown(fd, SHUT_WR)) return -1;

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
    return send_all(STDOUT_FILENO, buf + 1, used - 1) && errno != EPIPE;
}

// Forward one request at a time. Only the desktop parses JSON or decides freshness.
static int session(char *buf, size_t capacity) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    FILE *server;
    if (fd < 0 || connect_dashboard(fd, (struct timeval){.tv_sec = 3}) ||
        !(server = fdopen(fd, "r")) || send_all(fd, "", 1)) {
        fputs("raster: open a query-enabled Raster dashboard and retry\n", stderr);
        return 1;
    }
    int status = fgetc(server);
    if (status == '1') {
        fputs("raster: too many open query sessions\n", stderr);
        return 1;
    }
    if (status != '0') goto disconnected;
    signal(SIGPIPE, SIG_IGN);
    int partial = 0;
    for (;;) {
        ssize_t n = read(STDIN_FILENO, buf, capacity);
        if (n < 0 && errno == EINTR) continue;
        if (n < 0) { perror("raster: stdin"); return 1; }
        if (!n && !partial) return 0;
        if (!n) buf[n++] = '\n';
        for (char *p = buf; p < buf + n;) {
            char *nl = memchr(p, '\n', (size_t)(buf + n - p));
            char *end = nl ? nl + 1 : buf + n;
            if (send_all(fd, p, (size_t)(end - p))) goto disconnected;
            partial = !nl;
            p = end;
            if (nl) {
                size_t len;
                char *line = fgetln(server, &len);
                if (!line || !len || line[len - 1] != '\n') goto disconnected;
                if (send_all(STDOUT_FILENO, line, len)) return errno != EPIPE;
            }
        }
    }
disconnected:
    fputs("raster: dashboard connection interrupted\n", stderr);
    return 1;
}

int main(int argc, char **argv) {
    char buf[65536];
    if (argc == 2 && !strcmp(argv[1], "query")) return session(buf, sizeof buf);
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
