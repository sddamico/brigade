// Preloaded into brigade (`LD_PRELOAD`), it makes the Nth thing one brigade process does to the world the
// last, or fails it. A step is a call that changes a file, starts a process or sends a signal; reads aren't
// counted. It works on the binary as built, so brigade needs no hook of its own, and no step can be missed
// for lack of one. It's C because each function stands in for libc's own, which Blood's runtime calls itself.
//
// - `CRASH_IN`: the subcommand of the process to act in, such as `__exec`. Every other process, git and the
//   harness among them, is left alone.
// - `CRASH_AT`: the step to act on, from 1. 0 only traces.
// - `CRASH_HOW`: `kill` before the step, `fail` it with `ENOSPC`, or `torn`: half of a write reaches the
//   file, and then it fails.
// - `CRASH_TRACE`: a file that gets a line per step.

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

enum how { GOES_ON, KILL, FAIL, TORN };

// The process to act in, if this is it. One forked from it, on its way to exec, isn't.
static pid_t acting_in;
static unsigned act_at;
static enum how act_how;
static int trace = -1;
static atomic_uint steps;

// The libc function that this file's `name` stands in for.
#define REAL(name)                                                                                           \
    ({                                                                                                       \
        static _Atomic(void *) found;                                                                        \
        void *real = atomic_load(&found);                                                                    \
        if (!real) atomic_store(&found, real = dlsym(RTLD_NEXT, #name));                                     \
        if (!real) abort();                                                                                  \
        (__typeof__(&name))real;                                                                             \
    })

__attribute__((constructor)) static void read_plan(int argc, char **argv) {
    const char *process = getenv("CRASH_IN"), *at = getenv("CRASH_AT"), *how = getenv("CRASH_HOW");
    const char *trace_to = getenv("CRASH_TRACE");
    if (!process || !at || argc < 2 || strcmp(argv[1], process) != 0) return;
    const char *slash = strrchr(argv[0], '/');
    if (strcmp(slash ? slash + 1 : argv[0], "brigade") != 0) return;
    act_at = (unsigned)strtoul(at, NULL, 10);
    act_how = how && !strcmp(how, "fail") ? FAIL : how && !strcmp(how, "torn") ? TORN : KILL;
    if (trace_to) trace = REAL(open)(trace_to, O_CREAT | O_APPEND | O_WRONLY | O_CLOEXEC, 0600);
    acting_in = getpid();
}

static bool acts_here(void) { return acting_in && acting_in == getpid(); }

// Counts a step, and says how it should fail, if it should.
static enum how step(const char *what, const char *on) {
    if (!acts_here()) return GOES_ON;
    unsigned n = atomic_fetch_add(&steps, 1) + 1;
    char line[8192];
    int length = snprintf(line, sizeof line, "%u %s %s\n", n, what, on);
    if (length >= (int)sizeof line) abort();
    if (trace >= 0) (void)!REAL(write)(trace, line, (size_t)length);
    if (n != act_at) return GOES_ON;
    if (act_how == KILL) {
        REAL(kill)(acting_in, SIGKILL);
        for (;;) pause();
    }
    return act_how;
}

static int no_space(void) {
    errno = ENOSPC;
    return -1;
}

static bool changes(int flags) { return flags & (O_CREAT | O_TRUNC); }

#define MODE(flags)                                                                                          \
    ({                                                                                                       \
        va_list rest;                                                                                        \
        va_start(rest, flags);                                                                               \
        mode_t mode = (flags) & (O_CREAT | __O_TMPFILE) ? va_arg(rest, mode_t) : 0;                          \
        va_end(rest);                                                                                        \
        mode;                                                                                                \
    })

int open(const char *path, int flags, ...) {
    mode_t mode = MODE(flags);
    if (changes(flags) && step("open", path)) return no_space();
    return REAL(open)(path, flags, mode);
}

int open64(const char *path, int flags, ...) {
    mode_t mode = MODE(flags);
    if (changes(flags) && step("open", path)) return no_space();
    return REAL(open64)(path, flags, mode);
}

int openat(int dir, const char *path, int flags, ...) {
    mode_t mode = MODE(flags);
    if (changes(flags) && step("open", path)) return no_space();
    return REAL(openat)(dir, path, flags, mode);
}

int openat64(int dir, const char *path, int flags, ...) {
    mode_t mode = MODE(flags);
    if (changes(flags) && step("open", path)) return no_space();
    return REAL(openat64)(dir, path, flags, mode);
}

// A write to a regular file, which leaves out what brigade prints to a pipe.
ssize_t write(int fd, const void *bytes, size_t length) {
    struct stat file;
    if (fd > STDERR_FILENO && acts_here() && fstat(fd, &file) == 0 && S_ISREG(file.st_mode)) {
        char link[64], path[4096];
        snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
        ssize_t end = readlink(link, path, sizeof path - 1);
        path[end < 0 ? 0 : end] = 0;
        enum how how = step("write", path);
        if (how == TORN) (void)!REAL(write)(fd, bytes, length / 2);
        if (how) return no_space();
    }
    return REAL(write)(fd, bytes, length);
}

int rename(const char *from, const char *to) {
    return step("rename", to) ? no_space() : REAL(rename)(from, to);
}

int renameat(int from_dir, const char *from, int to_dir, const char *to) {
    return step("rename", to) ? no_space() : REAL(renameat)(from_dir, from, to_dir, to);
}

int unlink(const char *path) { return step("unlink", path) ? no_space() : REAL(unlink)(path); }

int unlinkat(int dir, const char *path, int flags) {
    return step("unlinkat", path) ? no_space() : REAL(unlinkat)(dir, path, flags);
}

int rmdir(const char *path) { return step("rmdir", path) ? no_space() : REAL(rmdir)(path); }

int mkdir(const char *path, mode_t mode) { return step("mkdir", path) ? no_space() : REAL(mkdir)(path, mode); }

int mkdirat(int dir, const char *path, mode_t mode) {
    return step("mkdir", path) ? no_space() : REAL(mkdirat)(dir, path, mode);
}

int chmod(const char *path, mode_t mode) { return step("chmod", path) ? no_space() : REAL(chmod)(path, mode); }

pid_t fork(void) { return step("fork", "") ? no_space() : REAL(fork)(); }

int posix_spawnp(pid_t *pid, const char *program, const posix_spawn_file_actions_t *actions,
                 const posix_spawnattr_t *attributes, char *const argv[], char *const env[]) {
    // What it runs, as `git worktree`: past its options and their values.
    char words[4096];
    int length = snprintf(words, sizeof words, "%s", program);
    for (int n = 1; argv[n] && n < 6 && length < (int)sizeof words; n++)
        length += snprintf(words + length, sizeof words - (size_t)length, " %s", argv[n]);
    for (char *c = words; *c; c++)
        if (*c == '\n') *c = ' ';
    return step("spawn", words) ? ENOSPC : REAL(posix_spawnp)(pid, program, actions, attributes, argv, env);
}

// A signal, not the check with 0 that a process is there.
int kill(pid_t pid, int signal) {
    char on[16];
    snprintf(on, sizeof on, "%d", pid);
    return signal && step("kill", on) ? no_space() : REAL(kill)(pid, signal);
}

int killpg(pid_t group, int signal) {
    char on[16];
    snprintf(on, sizeof on, "%d", group);
    return signal && step("killpg", on) ? no_space() : REAL(killpg)(group, signal);
}
