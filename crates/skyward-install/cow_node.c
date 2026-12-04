// Some recovery update engines immediately open a newly mapped COW before
// ueventd has created its /dev/block/dm-N node. Restrict the retry to that
// process and the same live COW mapping for the entire wait.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

// The Android linker can call open before shared-library constructors.
static int open_at_cwd(const char *path, int flags, int mode) {
    return syscall(SYS_openat, AT_FDCWD, path, flags | O_LARGEFILE, mode);
}

static bool cow_name(const char *sysfs, char name[128]) {
    int fd = syscall(SYS_openat, AT_FDCWD, sysfs, O_RDONLY | O_CLOEXEC, 0);
    if (fd < 0) return false;
    ssize_t n = read(fd, name, 127);
    close(fd);
    if (n <= 0 || n >= 127) return false;
    name[n] = 0;
    name[strcspn(name, "\n")] = 0;
    const char *end = strrchr(name, '-');
    if (end && strcmp(end, "-cow") == 0) return true;
    size_t len = strlen(name);
    return len >= 8 && strcmp(name + len - 8, "-cow-img") == 0;
}

static int wait_for_cow(int result, const char *path, int flags, int mode) {
    static const char prefix[] = "/dev/block/dm-";
    if (result >= 0 || errno != ENOENT || strncmp(path, prefix, sizeof(prefix) - 1) != 0) return result;
    const char *digits = path + sizeof(prefix) - 1;
    size_t len = strspn(digits, "0123456789");
    if (!len || len > 10 || digits[len]) return -1;
    char sysfs[64], expected[128], current[128];
    snprintf(sysfs, sizeof(sysfs), "/sys/class/block/dm-%s/dm/name", digits);
    if (cow_name(sysfs, expected)) {
        for (int i = 0; i < 200; ++i) {
            usleep(5000);
            if (!cow_name(sysfs, current) || strcmp(expected, current)) break;
            result = open_at_cwd(path, flags, mode);
            if (result >= 0) {
                if (cow_name(sysfs, current) && strcmp(expected, current) == 0) return result;
                close(result);
                errno = ESTALE;
                return -1;
            }
            if (errno != ENOENT) return -1;
        }
    }
    errno = ENOENT;
    return -1;
}

int open(const char *path, int flags, ...) {
    int mode = 0;
    if ((flags & O_CREAT) || ((flags & O_TMPFILE) == O_TMPFILE)) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, int);
        va_end(args);
    }
    return wait_for_cow(open_at_cwd(path, flags, mode), path, flags, mode);
}

int __open_2(const char *path, int flags) {
    // Preserve bionic's fortified failure for an omitted creation mode.
    if ((flags & O_CREAT) || ((flags & O_TMPFILE) == O_TMPFILE)) abort();
    return wait_for_cow(open_at_cwd(path, flags, 0), path, flags, 0);
}
