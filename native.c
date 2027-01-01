#ifdef __linux__
#define _GNU_SOURCE
#include <sys/prctl.h>
#include <sys/wait.h>
#include <time.h>
#endif
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <dirent.h>
#include <stdlib.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

// Keep closed standard streams from being reused as a lock, pipe or input
// file by the runtime. Startup calls this in ascending order before workers.
static int standard_stream(int fd, int flags) {
    if (fcntl(fd, F_GETFD) >= 0) return 1;
    if (errno != EBADF) return 0;
    int opened = open("/dev/null", flags);
    if (opened == fd) return 1;
    if (opened >= 0) close(opened);
    return 0;
}

// std.process uses posix_spawnp. Preserve launcher files in this process but
// prevent child processes from inheriting them. Enumerate actual descriptors
// rather than the soft limit, which a launcher can lower after opening a file.
static int private_descriptors(void) {
#if defined(__linux__) && defined(CLOSE_RANGE_CLOEXEC)
    if (close_range(3, UINT_MAX, CLOSE_RANGE_CLOEXEC) == 0) return 1;
#endif
#ifdef __linux__
    DIR *files = opendir("/proc/self/fd");
#else
    DIR *files = opendir("/dev/fd");
#endif
    if (!files) return 0;
    int ok = 0;
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(files);
        if (!entry) {
            ok = errno == 0;
            break;
        }
        if (entry->d_name[0] == '.') continue;
        char *end;
        long fd = strtol(entry->d_name, &end, 10);
        if (errno || *end || fd < 0 || fd > INT_MAX) break;
        if (fd < 3 || fd == dirfd(files)) continue;
        int flags = fcntl((int)fd, F_GETFD);
        if (flags < 0) {
            if (errno == EBADF) continue;
            break;
        }
        if (!(flags & FD_CLOEXEC) &&
            fcntl((int)fd, F_SETFD, flags | FD_CLOEXEC) < 0) break;
    }
    return closedir(files) == 0 && ok;
}

#ifdef __linux__
int gc_finish_children(void);

// Read-only commands (notably doctor) also create namespace helpers.
// They must never acquire a writer lock just to collect descendants.
// Keep per-step collection for long missions and cover every normal exit.
static void collect_at_exit(void) {
    (void)gc_finish_children();
}
#endif

int gc_protect_descriptors(void) {
#ifdef __linux__
    if (prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 ||
        atexit(collect_at_exit) != 0) return 0;
#endif
    return standard_stream(STDIN_FILENO, O_RDONLY) &&
           standard_stream(STDOUT_FILENO, O_WRONLY) &&
           standard_stream(STDERR_FILENO, O_WRONLY) &&
           private_descriptors();
}

// Keep the workspace lock until process exit, including error paths.
int gc_lock(void) {
#ifdef __APPLE__
    if (!private_descriptors()) return 0;
#endif
    umask(077);
    int fd = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) return 0;
    if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
        close(fd);
        return 0;
    }
    return 1;
}

// Called only after Foundation has joined all workers and collected their
// direct children. Never steal a live process handle from std.process.
int gc_finish_children(void) {
#ifdef __linux__
    const struct timespec tick = {0, 2000000};
    for (int n = 0; n < 100; ++n) {
        pid_t child;
        do {
            child = waitpid(-1, NULL, WNOHANG);
        } while (child > 0);
        if (child < 0 && errno == ECHILD) return 1;
        nanosleep(&tick, NULL);
    }
    return 0;
#else
    return 1;
#endif
}

int gc_detach_input(void) {
    int fd = open("/dev/null", O_RDONLY);
    if (fd < 0) return 0;
    if (fd == STDIN_FILENO) return 1;
    int ok = dup2(fd, STDIN_FILENO) >= 0;
    close(fd);
    return ok;
}

/* Select an isolation backend by compilation target, never by worker input. */
int gc_platform(void) {
#if defined(__APPLE__)
    return 1;
#elif defined(__linux__) && (defined(__aarch64__) || defined(__x86_64__))
    return 2;
#else
    return 0;
#endif
}

int gc_linux_x64(void) {
#if defined(__linux__) && defined(__x86_64__)
    return 1;
#else
    return 0;
#endif
}

// The TUI process opts in. POSIX exec resets caught signals before launching
// a controller child. Never call terminal APIs or allocate in a handler.
#include <signal.h>
#include <stdatomic.h>
_Static_assert(ATOMIC_INT_LOCK_FREE == 2, "terminal flags must be signal safe");
static atomic_int terminal_signal;

static void request_exit(int signo) {
    atomic_store_explicit(&terminal_signal, signo, memory_order_relaxed);
}

int gc_watch_terminal(void) {
    struct sigaction action = {0};
    action.sa_handler = request_exit;
    action.sa_flags = SA_RESTART;
    sigemptyset(&action.sa_mask);
    return sigaction(SIGINT, &action, NULL) == 0 &&
           sigaction(SIGTERM, &action, NULL) == 0 &&
           sigaction(SIGHUP, &action, NULL) == 0;
}

int gc_terminal_signal(void) {
    return atomic_load_explicit(&terminal_signal, memory_order_relaxed);
}

// Creation on POSIX already has umask 077 under the controller lock.
int gc_private_directory(void) { return 1; }
struct fdn_string;
int gc_private_header(const struct fdn_string *path) { (void)path; return 0; }
