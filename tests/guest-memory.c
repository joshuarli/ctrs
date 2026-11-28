/*
 * Huge pages and NUMA placement in a container (CTRS-17, CTRS-18). Built and
 * run by tests/guest-memory.sh; prints "<check> ok: ..." or "<check> FAIL: ...".
 *
 *   hugetlb MIB [NODE]         mmap(MAP_HUGETLB | log2(MIB MiB) << MAP_HUGE_SHIFT),
 *                              bound to NODE with mbind(MPOL_BIND) when given
 *   hugetlbfs FILE MIB [NODE]  the same, as a MAP_SHARED mapping of FILE on hugetlbfs
 *   anon NODE                  64 base pages bound to NODE with mbind(MPOL_BIND)
 *
 * The page size the kernel used comes from /proc/self/smaps (KernelPageSize).
 * Placement is checked twice: move_pages(2) with no target nodes reports each
 * page's node, and /proc/self/numa_maps must show the bind policy and N<NODE>.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#define MPOL_BIND 2
#define MPOL_MF_STRICT 1

static const char *check;

static int fail(const char *what)
{
    int error = errno;
    printf("%s FAIL: %s: %s (errno %d)\n", check, what, strerror(error), error);
    return 1;
}

/* KernelPageSize of the mapping that contains address, in KiB; 0 if not found. */
static unsigned long kernel_page_kib(void *address)
{
    char line[512];
    unsigned long start, end, kib = 0;
    int inside = 0;
    FILE *smaps = fopen("/proc/self/smaps", "r");
    if (!smaps) return 0;
    while (fgets(line, sizeof line, smaps)) {
        if (sscanf(line, "%lx-%lx ", &start, &end) == 2 && strchr(line, '-') < strchr(line, ' ')) {
            inside = (uintptr_t)address >= start && (uintptr_t)address < end;
        } else if (inside && sscanf(line, "KernelPageSize: %lu kB", &kib) == 1) {
            break;
        }
    }
    fclose(smaps);
    return kib;
}

/* The numa_maps line for the mapping at address, into line; 0 if not found. */
static int numa_maps_line(void *address, char *line, size_t size)
{
    char want[32];
    int found = 0;
    FILE *maps = fopen("/proc/self/numa_maps", "r");
    if (!maps) return 0;
    snprintf(want, sizeof want, "%lx ", (unsigned long)(uintptr_t)address);
    while (fgets(line, (int)size, maps)) {
        if (strncmp(line, want, strlen(want)) == 0) {
            found = 1;
            line[strcspn(line, "\n")] = 0;
            break;
        }
    }
    fclose(maps);
    return found;
}

static int bind_to(void *address, size_t length, int node)
{
    unsigned long mask = 1ul << node;
    return (int)syscall(SYS_mbind, address, length, MPOL_BIND, &mask, sizeof mask * 8, MPOL_MF_STRICT);
}

/* Every page_bytes page of [address, address + length) is on node. */
static int placed_on(void *address, size_t length, size_t page_bytes, int node, char *detail, size_t size)
{
    size_t count = length / page_bytes, i, wrong = 0;
    void **pages = calloc(count, sizeof *pages);
    int *status = calloc(count, sizeof *status);
    char line[1024], want[16];
    if (!pages || !status) return 0;
    for (i = 0; i < count; i++) pages[i] = (char *)address + i * page_bytes;
    if (syscall(SYS_move_pages, 0, count, pages, NULL, status, 0) != 0) {
        snprintf(detail, size, "move_pages: %s", strerror(errno));
        return 0;
    }
    for (i = 0; i < count; i++) wrong += status[i] != node;
    if (wrong) {
        snprintf(detail, size, "%zu of %zu pages off node %d (first status %d)", wrong, count, node, status[0]);
        return 0;
    }
    if (!numa_maps_line(address, line, sizeof line)) {
        snprintf(detail, size, "no numa_maps line");
        return 0;
    }
    snprintf(want, sizeof want, "bind:%d", node);
    if (!strstr(line, want)) {
        snprintf(detail, size, "numa_maps lacks %s: %s", want, line);
        return 0;
    }
    snprintf(want, sizeof want, " N%d=", node);
    if (!strstr(line, want)) {
        snprintf(detail, size, "numa_maps lacks%s: %s", want, line);
        return 0;
    }
    snprintf(detail, size, "move_pages: %zu/%zu on node %d; numa_maps: %s", count, count, node, line);
    return 1;
}

static int map_and_check(void *address, size_t length, size_t page_bytes, int node, const char *what)
{
    char detail[1200] = "";
    unsigned long kib;
    size_t i;
    if (node >= 0 && bind_to(address, length, node) != 0) return fail("mbind");
    for (i = 0; i < length; i += page_bytes) ((volatile char *)address)[i] = 1;
    kib = kernel_page_kib(address);
    if (kib * 1024 != page_bytes) {
        printf("%s FAIL: %s has KernelPageSize %lu kB, want %zu kB\n", check, what, kib, page_bytes / 1024);
        return 1;
    }
    if (node >= 0 && !placed_on(address, length, page_bytes, node, detail, sizeof detail)) {
        printf("%s FAIL: %s: %s\n", check, what, detail);
        return 1;
    }
    printf("%s ok: %s, KernelPageSize %lu kB%s%s\n", check, what, kib, node >= 0 ? "; " : "", detail);
    return 0;
}

static int shift_of(size_t bytes)
{
    int shift = 0;
    while ((1ul << shift) < bytes) shift++;
    return shift;
}

int main(int argc, char **argv)
{
    char what[256];
    if (argc < 3) {
        fprintf(stderr, "usage: %s hugetlb MIB [NODE] | hugetlbfs FILE MIB [NODE] | anon NODE\n", argv[0]);
        return 2;
    }
    check = argv[1];
    if (strcmp(check, "hugetlb") == 0) {
        size_t bytes = strtoul(argv[2], 0, 10) << 20;
        int node = argc > 3 ? atoi(argv[3]) : -1;
        void *p = mmap(0, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_HUGETLB | (shift_of(bytes) << MAP_HUGE_SHIFT), -1, 0);
        if (p == MAP_FAILED) return fail("mmap MAP_HUGETLB");
        snprintf(what, sizeof what, "MAP_HUGETLB|MAP_HUGE_%s", bytes >= 1ul << 30 ? "1GB" : bytes == 2ul << 20 ? "2MB" : argv[2]);
        return map_and_check(p, bytes, bytes, node, what);
    }
    if (strcmp(check, "hugetlbfs") == 0 && argc > 3) {
        size_t bytes = strtoul(argv[3], 0, 10) << 20;
        int node = argc > 4 ? atoi(argv[4]) : -1;
        int fd = open(argv[2], O_RDWR | O_CREAT, 0600);
        void *p;
        if (fd < 0) return fail("open");
        if (ftruncate(fd, (off_t)bytes) != 0) return fail("ftruncate");
        p = mmap(0, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED) return fail("mmap hugetlbfs file");
        snprintf(what, sizeof what, "MAP_SHARED %s (%s MiB)", argv[2], argv[3]);
        return map_and_check(p, bytes, bytes, node, what);
    }
    if (strcmp(check, "anon") == 0) {
        size_t page = (size_t)sysconf(_SC_PAGESIZE), bytes = 64 * page;
        void *p = mmap(0, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) return fail("mmap");
        snprintf(what, sizeof what, "64 base pages");
        return map_and_check(p, bytes, page, atoi(argv[2]), what);
    }
    return 2;
}
