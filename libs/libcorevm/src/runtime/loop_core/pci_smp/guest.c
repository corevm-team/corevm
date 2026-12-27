// Static PID 1 for the dedicated diskless Q35 guest only.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/io.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static volatile const uint32_t *ecam;
static pthread_barrier_t gate;
static void fail(const char *what) {
    dprintf(1, "PCI-SMP FAIL %s errno=%d\n", what, errno);
    for (;;) pause();
}

static void pin(int cpu) {
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    if (sched_setaffinity(0, sizeof set, &set) || sched_getcpu() != cpu)
        fail("affinity");
    if (ioperm(0xcf8, 8, 1)) fail("ioperm");
}

static void sync_pair(void) {
    int r = pthread_barrier_wait(&gate);
    if (r && r != PTHREAD_BARRIER_SERIAL_THREAD) fail("barrier");
}

static void *reader(void *arg) {
    int cpu = arg != NULL;
    pin(cpu);
    // Disabled CF8 selections delimit the measurement without writing PCI data.
    outl(0x534d5000u + 4u * cpu, 0xcf8);
    sync_pair();
    for (int i = 0; i < 4096; ++i) {
        if (!cpu) outl(0x80000000u, 0xcf8);
        sync_pair();
        uint32_t id = cpu ? *ecam : inl(0xcfc);
        if (id != 0x29c08086u || sched_getcpu() != cpu) fail("readback");
    }
    sync_pair();
    outl(0x534d5100u + 4u * cpu, 0xcf8);
    return NULL;
}

int main(void) {
    if (getpid() != 1) return 2;
    mkdir("/dev", 0755);
    mkdir("/sys", 0755);
    if (mount("devtmpfs", "/dev", "devtmpfs", 0, NULL)) fail("devtmpfs");
    if (mount("sysfs", "/sys", "sysfs", MS_RDONLY, NULL)) fail("sysfs");
    int online = open("/sys/devices/system/cpu/online", O_RDONLY);
    char buf[32];
    if (online < 0 || read(online, buf, sizeof buf) != 4 || memcmp(buf, "0-1\n", 4))
        fail("online");
    close(online);
    pin(0);
    outl(0x80000060u, 0xcf8);
    uint32_t low = inl(0xcfc);
    outl(0x80000064u, 0xcf8);
    if (inl(0xcfc) || low != 0xb0000001u) fail("PCIEXBAR");
    int fd = open("/dev/mem", O_RDONLY | O_SYNC);
    if (fd < 0) fail("guest-devmem");
    ecam = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0xb0000000u);
    close(fd);
    if (ecam == MAP_FAILED) fail("guest-ecam-map");
    if (*ecam != 0x29c08086u) fail("guest-ecam-id");
    dprintf(1, "PCI-SMP online=0-1 ecam=b0000000\n");
    pthread_t t;
    if (pthread_barrier_init(&gate, NULL, 2) || pthread_create(&t, NULL, reader, &gate))
        fail("threads");
    reader(NULL);
    if (pthread_join(t, NULL)) fail("join");
    dprintf(1, "PCI-SMP cpu0=cfc cpu1=ecam reads_each=4096 id=29c08086 PASS\n");
    for (;;) pause();
}
