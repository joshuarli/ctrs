/*
 * SCHED_FIFO progress in a container (CTRS-20). Built and run by
 * tests/sched-fifo-progress.sh; needs CAP_SYS_NICE and two allowed CPUs.
 *
 *   pair      crabc's getset shape: a FIFO 20 waiter sleeps 100 us at a time
 *             until a running ordinary thread on the same CPU makes itself
 *             FIFO 10 and spins; then the waiter sleeps 50-450 us and wakes,
 *             so every wakeup must preempt the owner.
 *   pair-sleep  the same, with the owner sleeping 1 ms once after it turns
 *             FIFO 10 and before it spins.
 *   saturate  one FIFO 10 spinner on every allowed CPU for SECONDS; an ordinary
 *             thread must keep making progress (RT throttling, fair server).
 *
 * Each trial runs in a child under RLIMIT_RTTIME; the parent watches the
 * progress counter from another CPU and kills the child when it stops for
 * longer than the stall limit. In saturate the parent shares the CPUs with
 * the spinners, so the ordinary thread times its own longest gap. Prints one line per trial and exits 0 when
 * every trial progressed, 1 on a stall or error, 77 when SCHED_FIFO is denied.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define OWNER_PRIORITY 10
#define WAITER_PRIORITY 20

struct shared {
    volatile uint64_t owner_ops;
    volatile uint64_t progress;
    volatile uint64_t self_gap_ms;
    volatile uint32_t phase;
    volatile uint32_t stop;
    volatile int error;
};

enum { PHASE_SETUP = 1, PHASE_RUN = 2, PHASE_DONE = 3, PHASE_DENIED = 4 };

static struct shared *shared;
static cpu_set_t allowed;
static int cpus[256];
static int ncpus;
static uint64_t run_ms = 1500;
static volatile uint32_t waiter_ready;
static volatile uint32_t owner_go;
static int owner_sleeps;

static uint64_t now_ms(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000u + (uint64_t)t.tv_nsec / 1000000u;
}

static void sleep_ns(long ns)
{
    struct timespec t = {0, ns};
    nanosleep(&t, 0);
}

static void pin(int cpu)
{
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    int error = pthread_setaffinity_np(pthread_self(), sizeof set, &set);
    if (error != 0) {
        shared->error = error;
        _exit(1);
    }
}

/* pthread_setschedparam, then read the policy back with pthread_getschedparam. */
static void set_fifo(int priority)
{
    struct sched_param p = {.sched_priority = priority};
    int policy = -1;
    int error = pthread_setschedparam(pthread_self(), SCHED_FIFO, &p);
    if (error != 0) {
        shared->error = error;
        shared->phase = PHASE_DENIED;
        _exit(77);
    }
    memset(&p, 0, sizeof p);
    if (pthread_getschedparam(pthread_self(), &policy, &p) != 0 || policy != SCHED_FIFO || p.sched_priority != priority) {
        shared->error = EINVAL;
        _exit(1);
    }
}

static void *waiter(void *argument)
{
    uint64_t state = 0x9e3779b97f4a7c15u;
    uint64_t deadline;
    (void)argument;
    pin(cpus[ncpus - 1]);
    set_fifo(WAITER_PRIORITY);
    __atomic_store_n(&waiter_ready, 1, __ATOMIC_RELEASE);
    while (!__atomic_load_n(&owner_go, __ATOMIC_ACQUIRE)) sleep_ns(100000);
    shared->phase = PHASE_RUN;
    deadline = now_ms() + run_ms;
    while (now_ms() < deadline) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        sleep_ns(50000 + (long)(state % 400000u));
        shared->progress++;
    }
    __atomic_store_n(&shared->stop, 1, __ATOMIC_RELEASE);
    return 0;
}

static int pair(void)
{
    pthread_t thread;
    pin(cpus[ncpus - 1]);
    if (pthread_create(&thread, 0, waiter, 0) != 0) return 1;
    while (!__atomic_load_n(&waiter_ready, __ATOMIC_ACQUIRE)) sleep_ns(100000);
    set_fifo(OWNER_PRIORITY);
    if (owner_sleeps) sleep_ns(1000000);
    __atomic_store_n(&owner_go, 1, __ATOMIC_RELEASE);
    while (!__atomic_load_n(&shared->stop, __ATOMIC_ACQUIRE)) shared->owner_ops++;
    pthread_join(thread, 0);
    return 0;
}

static void *spinner(void *argument)
{
    uint64_t deadline;
    pin(cpus[(intptr_t)argument]);
    set_fifo(OWNER_PRIORITY);
    deadline = now_ms() + run_ms;
    while (now_ms() < deadline) __atomic_add_fetch(&shared->owner_ops, 1, __ATOMIC_RELAXED);
    return 0;
}

static int saturate(void)
{
    pthread_t threads[256];
    intptr_t i;
    if (sched_setaffinity(0, sizeof allowed, &allowed) != 0) return 1;
    shared->phase = PHASE_RUN;
    for (i = 0; i < ncpus; i++) {
        if (pthread_create(&threads[i], 0, spinner, (void *)i) != 0) return 1;
    }
    uint64_t last = now_ms();
    while (!__atomic_load_n(&shared->stop, __ATOMIC_ACQUIRE)) {
        uint64_t t = now_ms();
        if (t - last > shared->self_gap_ms) shared->self_gap_ms = t - last;
        last = t;
        shared->progress++;
        sleep_ns(1000000);
    }
    for (i = 0; i < ncpus; i++) pthread_join(threads[i], 0);
    return 0;
}

static int trial(const char *scenario, int number, uint64_t stall_ms)
{
    struct rlimit rttime = {.rlim_cur = 8000000, .rlim_max = 9000000};
    uint64_t start = now_ms(), last_change, max_gap = 0, seen = 0, limit;
    uint32_t seen_phase = PHASE_SETUP;
    int status = 0, saturating = strcmp(scenario, "saturate") == 0;
    pid_t child;

    memset((void *)shared, 0, sizeof *shared);
    shared->phase = PHASE_SETUP;
    child = fork();
    if (child == 0) {
        setrlimit(RLIMIT_RTTIME, &rttime);
        _exit(saturating ? saturate() : pair());
    }
    if (child < 0) return 1;
    last_change = start;
    limit = start + run_ms + 10000;
    for (;;) {
        uint64_t t, progress;
        pid_t done = waitpid(child, &status, WNOHANG);
        if (done == child) break;
        sleep_ns(10000000);
        t = now_ms();
        progress = shared->progress;
        if (saturating && t - start >= run_ms) __atomic_store_n(&shared->stop, 1, __ATOMIC_RELEASE);
        if (progress != seen || shared->phase != seen_phase) {
            if (progress != seen && t - last_change > max_gap) max_gap = t - last_change;
            seen = progress;
            seen_phase = shared->phase;
            last_change = t;
        }
        if (t - last_change > stall_ms || t > limit) {
            char path[320], line[512];
            struct dirent *entry;
            DIR *tasks;
            printf("%s trial %d STALL: phase %u, progress %llu, owner ops %llu, no progress for %llu ms\n", scenario, number,
                   shared->phase, (unsigned long long)progress, (unsigned long long)shared->owner_ops,
                   (unsigned long long)(t - last_change));
            snprintf(path, sizeof path, "/proc/%d/task", child);
            tasks = opendir(path);
            while (tasks && (entry = readdir(tasks))) {
                FILE *stat;
                if (entry->d_name[0] == '.') continue;
                snprintf(path, sizeof path, "/proc/%d/task/%s/stat", child, entry->d_name);
                stat = fopen(path, "r");
                if (!stat) continue;
                if (fgets(line, sizeof line, stat)) printf("  task %s", line);
                fclose(stat);
            }
            if (tasks) closedir(tasks);
            kill(child, SIGKILL);
            waitpid(child, &status, 0);
            return 1;
        }
    }
    if (WIFEXITED(status) && WEXITSTATUS(status) == 77) {
        printf("%s trial %d: SCHED_FIFO denied (error %d)\n", scenario, number, shared->error);
        return 77;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("%s trial %d FAIL: child status %#x, error %d\n", scenario, number, status, shared->error);
        return 1;
    }
    if (saturating) max_gap = shared->self_gap_ms;
    if (max_gap > stall_ms) {
        printf("%s trial %d STALL: progress %llu, longest gap %llu ms\n", scenario, number,
               (unsigned long long)shared->progress, (unsigned long long)max_gap);
        return 1;
    }
    printf("%s trial %d ok: progress %llu, owner ops %llu, longest gap %llu ms, %llu ms\n", scenario, number,
           (unsigned long long)shared->progress, (unsigned long long)shared->owner_ops, (unsigned long long)max_gap,
           (unsigned long long)(now_ms() - start));
    return 0;
}

int main(int argc, char **argv)
{
    int i, trials, result = 0;
    uint64_t stall_ms;
    const char *scenario;

    setvbuf(stdout, 0, _IOLBF, 0);
    if (argc < 3) {
        fprintf(stderr, "usage: %s pair|pair-sleep|saturate TRIALS [RUN_MS [STALL_MS]]\n", argv[0]);
        return 2;
    }
    scenario = argv[1];
    owner_sleeps = strcmp(scenario, "pair-sleep") == 0;
    if (strcmp(scenario, "pair") != 0 && !owner_sleeps && strcmp(scenario, "saturate") != 0) return 2;
    trials = atoi(argv[2]);
    if (argc > 3) run_ms = strtoull(argv[3], 0, 10);
    stall_ms = argc > 4 ? strtoull(argv[4], 0, 10) : 2000;
    if (sched_getaffinity(0, sizeof allowed, &allowed) != 0) return 1;
    for (i = 0; i < CPU_SETSIZE && ncpus < 256; i++) {
        if (CPU_ISSET(i, &allowed)) cpus[ncpus++] = i;
    }
    if (ncpus < 2) {
        fprintf(stderr, "needs two allowed CPUs\n");
        return 2;
    }
    shared = mmap(0, sizeof *shared, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (shared == MAP_FAILED) return 1;
    {
        cpu_set_t watch;
        CPU_ZERO(&watch);
        CPU_SET(cpus[0], &watch);
        sched_setaffinity(0, sizeof watch, &watch);
    }
    printf("%s: %d allowed CPUs, %d trials, %llu ms each, stall limit %llu ms\n", scenario, ncpus, trials,
           (unsigned long long)run_ms, (unsigned long long)stall_ms);
    for (i = 1; i <= trials; i++) {
        int r = trial(scenario, i, stall_ms);
        if (r == 77) return 77;
        if (r != 0) result = 1;
    }
    return result;
}
