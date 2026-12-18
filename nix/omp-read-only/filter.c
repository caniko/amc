#include <errno.h>
#include <linux/landlock.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

// A read-only filesystem mount still permits connections to project sockets.
// Install on the worker thread and its descendants, not the inference relay.
int restrict_worker(void) {
    // OMP probes an abstract Unix socket for session locks in the private netns.
    // Restrict pathname sockets from outside this domain, not socket creation.
    struct landlock_ruleset_attr rules = {
        .handled_access_fs = LANDLOCK_ACCESS_FS_RESOLVE_UNIX,
    };
    int fd = syscall(SYS_landlock_create_ruleset, &rules, sizeof(rules), 0);
    if (fd < 0) return -errno;
    int result = 0;
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 ||
        syscall(SYS_landlock_restrict_self, fd, 0) < 0)
        result = -errno;
    close(fd);
    return result;
}
