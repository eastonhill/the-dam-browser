// SanitizerCoverage edge collection for Fuzzilli, after Fuzzilli's
// Targets/coverage.c (Apache-2.0, Google LLC). Built by build.rs with the
// system C compiler, so this file itself is not instrumented.
//
// Fuzzilli creates a shared memory bitmap and passes its name in SHM_ID; every
// instrumented edge sets its bit the first time it runs, and the guard is then
// zeroed so later hits cost nothing. Fuzzilli resets the guards between
// executions through __sanitizer_cov_reset_edgeguards().

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define SHM_SIZE 0x200000
#define MAX_EDGES ((SHM_SIZE - 4) * 8)

struct shmem_data {
    uint32_t num_edges;
    unsigned char edges[];
};

static struct shmem_data *shmem;
static uint32_t *edges_start, *edges_stop;

void __sanitizer_cov_reset_edgeguards(void) {
    uint64_t n = 0;
    for (uint32_t *x = edges_start; x < edges_stop && n < MAX_EDGES; x++)
        *x = ++n;
}

// On ELF every module's constructor passes the bounds of the one merged
// __sancov_guards section, so the first call sets everything up and the
// others return early.
void __sanitizer_cov_trace_pc_guard_init(uint32_t *start, uint32_t *stop) {
    if (start == stop || *start)
        return;
    if (edges_start != NULL || edges_stop != NULL) {
        fprintf(stderr, "[COV] coverage instrumentation is only supported for a single module\n");
        _exit(-1);
    }
    edges_start = start;
    edges_stop = stop;

    const char *key = getenv("SHM_ID");
    if (!key) {
        shmem = (struct shmem_data *)calloc(1, SHM_SIZE);
    } else {
        int fd = shm_open(key, O_RDWR, S_IRUSR | S_IWUSR);
        if (fd < 0) {
            fprintf(stderr, "[COV] failed to open shared memory %s: %s\n", key, strerror(errno));
            _exit(-1);
        }
        shmem = (struct shmem_data *)mmap(0, SHM_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (shmem == MAP_FAILED) {
            fprintf(stderr, "[COV] failed to mmap shared memory\n");
            _exit(-1);
        }
    }
    __sanitizer_cov_reset_edgeguards();
    shmem->num_edges = (uint32_t)(stop - start);
    fprintf(stderr, "[COV] edge counters initialized: %u edges\n", shmem->num_edges);
}

void __sanitizer_cov_trace_pc_guard(uint32_t *guard) {
    uint32_t index = *guard;
    if (!index)
        return;
    shmem->edges[index / 8] |= 1 << (index % 8);
    *guard = 0;
}

// Number of edges hit since the last reset (for the CLI's --coverage report).
uint32_t slop_cov_edges_hit(void) {
    if (!shmem)
        return 0;
    uint32_t hit = 0;
    for (uint32_t i = 0; i < (shmem->num_edges + 7) / 8 + 1 && i < SHM_SIZE - 4; i++)
        hit += (uint32_t)__builtin_popcount(shmem->edges[i]);
    return hit;
}

uint32_t slop_cov_edges_total(void) {
    return shmem ? shmem->num_edges : 0;
}
