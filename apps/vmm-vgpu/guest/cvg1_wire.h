/* Guest driver and userspace conformance checks. */
#ifndef COREVM_CVG1_WIRE_H
#define COREVM_CVG1_WIRE_H
#include "cvg1_uapi.h"
#define CVG1_FEATURE 23
#define CVG1_HEADER 24
#define CVG1_OUT (CVG1_HEADER + 4 + CVG1_RGBA_BYTES)
#define CVG1_IN (CVG1_HEADER + CVG1_RGBA_BYTES)

static const __u8 cvg1_probe_v1[32] = {
    'C','V','G','1', 64,0,64,0, 4,64,0,0, 0,64,0,0,
    1,0,0,0, 24,0,0,0, 1,0xc0,0,0, 1,0xc1,0,0
};

static inline unsigned int cvg1_probe_state(const __u8 *p)
{
    static const __u8 absent[32] = {0};
    if (!memcmp(p, absent, sizeof(absent)))
        return CVG1_WORKER_UNAVAILABLE;
    return memcmp(p, cvg1_probe_v1, 32) ? CVG1_BAD_PROBE : CVG1_READY;
}

static inline void cvg1_prepare(__u8 *out)
{
    memset(out, 0, CVG1_HEADER);
    out[0] = 1;
    out[1] = 0xc0;
    memcpy(out + CVG1_HEADER, "CVG1", 4);
}

static inline int cvg1_result(const __u8 *in, unsigned int used)
{
    static const __u8 ok[CVG1_HEADER] = {1, 0xc1};
    static const __u8 invalid[CVG1_HEADER] = {5, 0x12};
    static const __u8 failed[CVG1_HEADER] = {0, 0x12};
    if (used == CVG1_IN && !memcmp(in, ok, CVG1_HEADER))
        return 0;
    if (used == CVG1_HEADER && !memcmp(in, invalid, CVG1_HEADER))
        return -EINVAL;
    if (used == CVG1_HEADER && !memcmp(in, failed, CVG1_HEADER))
        return -EIO;
    return -EPROTO;
}
#endif
