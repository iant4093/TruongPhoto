// macOS only. The packaged server starts watching stdin *after* loading
// weights. An earlier app crash could strand a multi-GB process or cause
// an exit inside its startup code. Watch the desktop pipe from the start.
//
// This single-threaded launcher becomes llama-server in place. Its PID,
// CPU accounting, stderr, and the desktop's ordinary kill/wait remain the
// same. A tiny child sleeps until the desktop or the server goes away.
// It accepts no PID, path or commands from the pipe.
#include <errno.h>
#include <libproc.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static void watch_desktop(pid_t server, int lifetime) {
    close(STDOUT_FILENO);
    close(STDERR_FILENO);
    // The write end keeps the server's built-in stdin monitor quiet until
    // we have stopped it. If the server exits first the reader disappears.
    struct pollfd fds[2] = {
        { .fd = STDIN_FILENO, .events = POLLIN },
        { .fd = lifetime, .events = 0 }
    };
    for (;;) {
        int ready = poll(fds, 2, -1);
        if (ready < 0 && errno == EINTR) continue;
        if (ready > 0 && fds[1].revents) _exit(0);
        if (ready > 0 && (fds[0].revents & POLLIN)) {
            char ignored[64];
            ssize_t n = read(STDIN_FILENO, ignored, sizeof(ignored));
            if (n > 0 || (n < 0 && errno == EINTR)) continue;
        }
        // Only our own, still-living parent can be the model server.
        if (getppid() == server) kill(server, SIGKILL);
        _exit(0);
    }
}

int main(int argc, char **argv) {
    char path[PROC_PIDPATHINFO_MAXSIZE];
    const pid_t server = getpid();
    if (argc < 2 || proc_pidpath(server, path, sizeof(path)) <= 0) return 126;
    char *name = strrchr(path, '/');
    if (!name) return 126;
    ++name;
    const size_t room = sizeof(path) - (size_t)(name - path);
    if (strlcpy(name, "llama-server", room) >= room) return 126;

    int lifetime[2];
    if (pipe(lifetime) != 0) {
        perror("chat lifetime pipe");
        return 126;
    }
    pid_t guard = fork();
    if (guard < 0) {
        perror("chat lifetime guard");
        return 126;
    }
    if (guard == 0) {
        close(lifetime[0]);
        watch_desktop(server, lifetime[1]);
        _exit(1);
    }
    close(lifetime[1]);
    if (dup2(lifetime[0], STDIN_FILENO) == -1) return 126;
    close(lifetime[0]);

    argv[0] = path;
    execv(path, argv);
    perror("start packaged llama-server");
    return 126;
}
