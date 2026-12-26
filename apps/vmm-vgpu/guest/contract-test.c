/* Local ABI checks. Link with --wrap=ioctl. No device or kernel required. */
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include "cvg1_wire.h"

static unsigned frames, queries, opens, closes;
static int current = -1;
int __real_open(const char *, int, ...);
int __real_close(int);

int __wrap_open(const char *path, int flags, ...)
{
    assert(current == -1 && opens == closes && opens == frames);
    ++opens;
    current = __real_open(path, flags);
    return current;
}

int __wrap_close(int fd)
{
    assert(current == fd && frames == opens && queries == 2 * opens);
    current = -1;
    ++closes;
    return __real_close(fd);
}
static unsigned char previous[CVG1_RGBA_BYTES];

int __wrap_ioctl(int fd, unsigned long op, void *arg)
{
    const char *fault = getenv("FAULT");
    assert(fd >= 0 && fd == current && fault);
    if (op == CVG1_STATUS_V1) {
        struct cvg1_status_v1 *s = arg;
        ++queries;
        assert(queries == frames + opens && opens == closes + 1);
        if (queries == 3 && !strcmp(fault,"successor")) { errno = ENODEV; return -1; }
        /* The old open file is dead even if a replacement has the same ABI. */
        if (queries == 4 && !strcmp(fault,"removed-final")) {
            assert(frames == 2 && opens == 2 && closes == 1);
            errno = ENODEV;
            return -1;
        }
        s->abi = CVG1_ABI_V1;
        s->state = CVG1_READY;
        /* Independent LE words from linux_probe_follows_pci_caps_before_driver_ok. */
        const uint32_t words[] = {0x31475643,0x00400040,16388,16384,1,24,0xc001,0xc101};
        for (unsigned i=0; i<32; ++i)
            s->probe[i] = words[i/4] >> (8*(i%4));
        if (!strcmp(fault,"worker")) {
            memset(s->probe,0,32);
            s->state = cvg1_probe_state(s->probe);
        }
        if (frames == 1) {
            if (!strcmp(fault,"disconnect")) { errno = ENODEV; return -1; }
            if (!strcmp(fault,"failed")) s->state = CVG1_SESSION_FAILED;
            if (!strcmp(fault,"lost")) s->state = CVG1_WORKER_UNAVAILABLE;
        }
        if (!strcmp(fault,"abi")) ++s->abi;
        if (!strcmp(fault,"length")) ++s->probe[8];
        if (!strcmp(fault,"header")) ++s->probe[20];
        if (!strcmp(fault,"version") && frames == 1) ++s->probe[16];
        if (!strcmp(fault,"reset") && frames == 2) memset(s->probe,0,32);
        return 0;
    }
    assert(op == CVG1_SUBMIT_V1 && queries == (frames ? 3u : 1u) && frames < 2);
    if (frames == 1)
        assert(strcmp(fault,"disconnect") && strcmp(fault,"failed") &&
               strcmp(fault,"lost") && strcmp(fault,"version"));
    struct cvg1_submit_v1 *job = arg;
    assert(job->abi == 1 && job->bytes == 16384);
    unsigned char *pixels = (void *)(uintptr_t)job->rgba;
    assert(pixels);
    if (frames) assert(memcmp(previous,pixels,sizeof(previous)));
    memcpy(previous,pixels,sizeof(previous));
    unsigned char out[CVG1_OUT], in[CVG1_IN] = {1,0xc1};
    cvg1_prepare(out);
    memcpy(out+28,pixels,16384);
    assert(!memcmp(out,"\x01\xc0\0\0",4) && !memcmp(out+24,"CVG1",4));
    for (unsigned i=4; i<24; ++i) assert(!out[i]);
    for (unsigned i=0; i<16384; ++i)
        in[24+i] = i%4 == 3 ? out[28+i] : 255-out[28+i];
    if (!strcmp(fault,"alpha")) in[27]^=1;
    if (!strcmp(fault,"rgb")) in[24]^=1;
    if (!strcmp(fault,"reserved")) in[23]=1;
    if (!strcmp(fault,"opcode")) in[1]=0x11;
    unsigned used = CVG1_IN;
    if (!strcmp(fault,"short")) --used;
    if (!strcmp(fault,"long")) ++used;
    if (!strcmp(fault,"empty")) used=0;
    if (!strcmp(fault,"backend")) { in[0]=0; in[1]=0x12; used=24; }
    if (!strcmp(fault,"invalid")) { in[0]=5; in[1]=0x12; used=24; }
    int rc = cvg1_result(in,used);
    if (rc) { errno=-rc; return -1; }
    memcpy(pixels,in+24,16384);
    ++frames;
    return 0;
}
