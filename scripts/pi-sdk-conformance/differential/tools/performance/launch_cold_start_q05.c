#define _GNU_SOURCE

#include <fcntl.h>
#include <inttypes.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static uint64_t monotonic_ns(void) {
    struct timespec stamp;
    if (clock_gettime(CLOCK_MONOTONIC, &stamp) != 0) {
        perror("clock_gettime");
        exit(2);
    }
    return (uint64_t)stamp.tv_sec * UINT64_C(1000000000) + (uint64_t)stamp.tv_nsec;
}

int main(int argc, char *argv[]) {
    if (argc < 2) {
        fputs("expected an absolute observer executable and its arguments\n", stderr);
        return 2;
    }
    int output[2];
    if (pipe2(output, O_CLOEXEC) != 0) {
        perror("pipe2");
        return 2;
    }
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions) != 0 ||
        posix_spawn_file_actions_adddup2(&actions, output[1], STDOUT_FILENO) != 0) {
        fputs("could not attach the observer's stdout\n", stderr);
        return 2;
    }
    FILE *stream = fdopen(output[0], "r");
    if (!stream) {
        perror("fdopen");
        return 2;
    }
    pid_t child;
    // Use a small separate launcher. On Linux the child's wait4 high-water
    // mark can include resident pages from before exec.
    const uint64_t start = monotonic_ns();
    const int error = posix_spawn(&child, argv[1], &actions, NULL, argv + 1, environ);
    close(output[1]);
    posix_spawn_file_actions_destroy(&actions);
    if (error != 0) {
        fprintf(stderr, "could not launch observer (posix_spawn error %d)\n", error);
        return 2;
    }
    char *line = NULL;
    size_t capacity = 0;
    const ssize_t size = getline(&line, &capacity, stream);
    const uint64_t received = monotonic_ns();
    const int extra = fgetc(stream);
    const int read_error = ferror(stream);
    fclose(stream);
    int status;
    struct rusage usage;
    if (wait4(child, &status, 0, &usage) != child) {
        perror("wait4");
        free(line);
        return 2;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0 || read_error ||
        size <= 0 || line[size - 1] != '\n' || extra != EOF) {
        fprintf(stderr, "observer must exit successfully after one complete result line (status %d)\n", status);
        free(line);
        return 2;
    }
    if (fwrite(line, 1, (size_t)size, stdout) != (size_t)size) {
        free(line);
        return 2;
    }
    free(line);
    printf("{\"pid\":%ld,\"start_ns\":%" PRIu64 ",\"first_result_ns\":%" PRIu64
           ",\"peak_rss_kib\":%ld}\n", (long)child, start, received, usage.ru_maxrss);
    return fflush(stdout) == 0 ? 0 : 2;
}
