#ifdef __linux__
#define _GNU_SOURCE
#endif
#include <fcntl.h>
// Keep the workspace lock until process exit, including error paths.
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>
int gc_lock(void) {
    umask(077);
    int fd = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) return 0;
    return flock(fd, LOCK_EX | LOCK_NB) == 0;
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
#elif defined(__linux__) && defined(__aarch64__)
    return 2;
#else
    return 0;
#endif
}
