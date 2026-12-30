/* Disposable native Codex stand-in for scripts/test_restart_sessions.py.
 * It runs exclusively in the test's private PID namespace and temporary homes. */
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <unistd.h>

static void fail(const char *what) {
    perror(what);
    exit(2);
}

static void path_from_file(const char *file, char *buf, size_t size) {
    FILE *input = fopen(file, "r");
    if (!input || !fgets(buf, size, input))
        fail(file);
    buf[strcspn(buf, "\n")] = '\0';
    fclose(input);
}

static void ignore_first_term(int sig) {
    signal(sig, SIG_DFL);
}

/* A client that is still writing when it is told to end. */
static void save_and_exit(int sig) {
    (void)sig;
    sleep(1);
    int saved = open("saved", O_WRONLY | O_CREAT, 0600);
    _exit(saved < 0 ? 2 : 0);
}

static void exit_cleanly(int sig) {
    (void)sig;
    _exit(0);
}

static void start_tool(void) {
    pid_t child = fork();
    if (child < 0)
        fail("fork tool");
    if (child == 0) {
        if (setsid() < 0) _exit(2);
        execl("/bin/sleep", "sleep", "120", (char *)NULL);
        _exit(127);
    }
    FILE *out = fopen("tools", "a");
    if (!out) fail("record tool");
    fprintf(out, "%ld\n", (long)child);
    fclose(out);
}

int main(int argc, char **argv) {
    const char *home = getenv("CODEX_HOME");
    char id[64], relative[512], path[4096];
    path_from_file("session.id", id, sizeof(id));
    path_from_file("rollout.path", relative, sizeof(relative));
    if (!home || !isatty(0) || !isatty(1) || !isatty(2))
        return 2;
    if (access("fail-resume", F_OK) == 0 || unlink("fail-once") == 0)
        return 17;
    if (unlink("exit-once") == 0)
        return 0;
    if (access("allow-clean-exit", F_OK) == 0)
        signal(SIGUSR1, exit_cleanly);
    if (access("save-first", F_OK) == 0) {
        signal(SIGTERM, save_and_exit);
        signal(SIGHUP, save_and_exit);
    }
    if (access("never-ends", F_OK) == 0) {
        signal(SIGTERM, SIG_IGN);
        signal(SIGHUP, SIG_IGN);
    }
    if (access("keep-tool", F_OK) == 0)
        start_tool();
    if (unlink("ignore-first-term") == 0)
        signal(SIGTERM, ignore_first_term);
    if (access("untracked", F_OK) != 0) {
        const char *sqlite = getenv("CODEX_SQLITE_HOME");
        snprintf(path, sizeof(path), "%s/state_5.sqlite", sqlite ? sqlite : home);
        if (access("idle", F_OK) != 0 && open(path, O_RDWR | O_CREAT, 0600) < 0)
            fail("sqlite state");
        snprintf(path, sizeof(path), "%s/%s", home, relative);
        if (open(path, O_WRONLY | O_APPEND) < 0)
            fail("rollout");
        snprintf(path, sizeof(path), "%s/thread-writer-locks/%s.lock", home, id);
        int lock = open(path, O_RDWR | O_CREAT, 0600);
        if (lock < 0 || flock(lock, LOCK_EX | LOCK_NB) < 0)
            fail("thread writer lease");
    }
    if (access("secondary.path", F_OK) == 0) {
        path_from_file("secondary.lock", path, sizeof(path));
        int writer = open(path, O_RDWR | O_CREAT, 0600);
        if (writer < 0 || flock(writer, LOCK_EX | LOCK_NB) < 0)
            fail("second writer");
        path_from_file("secondary.path", path, sizeof(path));
        if (open(path, O_WRONLY | O_APPEND) < 0)
            fail("second log");
    }
    int resume = access("started", F_OK) == 0;
    if (resume && access("delay-report", F_OK) == 0)
        usleep(350000);
    FILE *report = fopen(resume ? "resumed.tmp" : "started.tmp", "w");
    if (!report)
        fail("write test observation");
    snprintf(path, sizeof(path), "%s/auth.json", home);
    FILE *auth = fopen(path, "r");
    char data[4096] = {0};
    if (!auth || !fread(data, 1, sizeof(data) - 1, auth))
        fail("read fixture credentials");
    fclose(auth);
    const char *owner = strstr(data, "\"demo-alpha\"") ? "alpha" :
                        strstr(data, "\"demo-beta\"") ? "beta" : "unknown";
    FILE *env = fopen("environment", "w");
    if (!env) fail("record environment");
    fprintf(env, "%s\n%s\n", getenv("VIRTUAL_ENV") ? getenv("VIRTUAL_ENV") : "",
            getenv("PATH") ? getenv("PATH") : "");
    fclose(env);
    fprintf(report, "%ld\n%s\n%s\n", (long)getpid(), home, owner);
    for (int i = 1; i < argc; ++i)
        fprintf(report, "%s\n", argv[i]);
    fclose(report);
    if (rename(resume ? "resumed.tmp" : "started.tmp", resume ? "resumed" : "started") != 0)
        fail("publish test observation");
    for (;;) pause();
}
