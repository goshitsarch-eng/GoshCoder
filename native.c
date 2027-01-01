#ifdef __linux__
#define _GNU_SOURCE
#include <errno.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <time.h>
#endif
#include <fcntl.h>
// Keep the workspace lock until process exit, including error paths.
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>
#ifdef __APPLE__
#include <errno.h>

// std.process launches via posix_spawnp. Preserve any open file in the
// controller, but do not let a child inherit the launcher's descriptors.
static int private_descriptors(void) {
    const int limit = getdtablesize();
    if (limit < 3) return 0;
    for (int fd = 3; fd < limit; ++fd) {
        const int flags = fcntl(fd, F_GETFD);
        if (flags < 0) {
            if (errno != EBADF) return 0;
            continue;
        }
        if (!(flags & FD_CLOEXEC) &&
            fcntl(fd, F_SETFD, flags | FD_CLOEXEC) < 0) return 0;
    }
    return 1;
}
#endif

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
#ifdef __linux__
    // Adopt detached descendants of bubblewrap, including on timeout. Some
    // container init processes never collect them. Only the controller opts in.
    if (prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0) {
        close(fd);
        return 0;
    }
#endif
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
