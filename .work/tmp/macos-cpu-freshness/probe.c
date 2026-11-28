#include <errno.h>
#include <inttypes.h>
#include <mach/mach.h>
#include <mach/mach_host.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static void require(kern_return_t code, const char *call) {
    if (code != KERN_SUCCESS) {
        fprintf(stderr, "%s: %s\n", call, mach_error_string(code));
        exit(1);
    }
}

int main(void) {
    host_t host = mach_host_self();
    const struct timespec delay = {.tv_sec = 0, .tv_nsec = 25000000};
    for (unsigned sample = 0; sample < 64; ++sample) {
        uint64_t start = mach_absolute_time();
        host_cpu_load_info_data_t aggregate;
        mach_msg_type_number_t aggregate_count = HOST_CPU_LOAD_INFO_COUNT;
        require(host_statistics(host, HOST_CPU_LOAD_INFO, (host_info_t)&aggregate,
                                &aggregate_count), "host_statistics");
        natural_t cpu_count;
        processor_info_array_t processors;
        mach_msg_type_number_t count;
        require(host_processor_info(host, PROCESSOR_CPU_LOAD_INFO, &cpu_count,
                                    &processors, &count), "host_processor_info");
        if (!cpu_count || count != cpu_count * PROCESSOR_CPU_LOAD_INFO_COUNT) {
            fprintf(stderr, "unexpected processor count: %u %u\n", cpu_count, count);
            return 1;
        }
        uint32_t states[CPU_STATE_MAX] = {};
        for (unsigned i = 0; i < count; ++i) {
            states[i % CPU_STATE_MAX] += (uint32_t)processors[i];
        }
        require(vm_deallocate(mach_task_self(), (vm_address_t)processors,
                             count * sizeof(*processors)), "vm_deallocate");
        printf("%u %" PRIu64 " %u", sample, start, cpu_count);
        for (unsigned i = 0; i < CPU_STATE_MAX; ++i) {
            printf(" %u", aggregate.cpu_ticks[i]);
        }
        for (unsigned i = 0; i < CPU_STATE_MAX; ++i) {
            printf(" %u", states[i]);
        }
        putchar('\n');
        while (nanosleep(&delay, NULL) && errno == EINTR) {}
    }
    require(mach_port_deallocate(mach_task_self(), host), "mach_port_deallocate");
    return 0;
}
