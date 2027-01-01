/* Direct checks for the POSIX calls that Foundation imports. */
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <signal.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/prctl.h>
#endif

int gc_platform(void);
int gc_watch_terminal(void);
int gc_terminal_signal(void);
int gc_linux_x64(void);
int gc_protect_descriptors(void);
int gc_lock(void);
int gc_finish_children(void);
int gc_detach_input(void);

int main(void) {
#if defined(__APPLE__)
    assert(gc_platform() == 1);
#elif defined(__linux__)
    assert(gc_platform() == 2);
#endif
#if defined(__linux__) && defined(__x86_64__)
    assert(gc_linux_x64() == 1);
#else
    assert(gc_linux_x64() == 0);
#endif
    // Match the real startup path, including read-only commands without a lock.
    assert(gc_protect_descriptors() == 1);
#ifdef __linux__
    int at_start = 0;
    assert(prctl(PR_GET_CHILD_SUBREAPER, &at_start, 0, 0, 0) == 0 && at_start);
#endif
    assert(gc_lock() == 1);
    assert(umask(077) == 077);
    pid_t child = fork();
    assert(child >= 0);
    if (!child)
        _exit(gc_lock() == 0 ? 0 : 1);
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
#ifdef __linux__
    int enabled = 0;
    assert(prctl(PR_GET_CHILD_SUBREAPER, &enabled, 0, 0, 0) == 0 && enabled);
    // A detached grandchild must be adopted, then reaped at the idle boundary.
    child = fork();
    assert(child >= 0);
    if (child == 0) {
        pid_t grandchild = fork();
        if (grandchild == 0) _exit(0);
        _exit(grandchild < 0 ? 1 : 0);
    }
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
#endif
    assert(gc_finish_children() == 1);
    assert(waitpid(-1, NULL, WNOHANG) == -1 && errno == ECHILD);
    char byte;
    assert(read(STDIN_FILENO, &byte, 1) == 1 && byte == 'a');
    assert(gc_detach_input() == 1);
    assert(read(STDIN_FILENO, &byte, 1) == 0);
    assert(close(STDIN_FILENO) == 0);
    assert(gc_detach_input() == 1);
    assert(read(STDIN_FILENO, &byte, 1) == 0);
    assert(gc_watch_terminal() == 1);
    assert(gc_terminal_signal() == 0);
    assert(raise(SIGINT) == 0 && gc_terminal_signal() == SIGINT);
    assert(raise(SIGTERM) == 0 && gc_terminal_signal() == SIGTERM);
    assert(raise(SIGHUP) == 0 && gc_terminal_signal() == SIGHUP);
    puts("native isolation target, lock, umask and input detachment ok");
    return 0;
}
