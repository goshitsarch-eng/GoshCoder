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
