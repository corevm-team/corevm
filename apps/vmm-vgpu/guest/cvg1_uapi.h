/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
#ifndef COREVM_CVG1_UAPI_H
#define COREVM_CVG1_UAPI_H
#include <linux/ioctl.h>
#include <linux/types.h>

#define CVG1_ABI_V1 1
#define CVG1_RGBA_BYTES 16384
#define CVG1_READY 1
#define CVG1_WORKER_UNAVAILABLE 2
#define CVG1_BAD_PROBE 3
#define CVG1_SESSION_FAILED 4

/* Native-endian ioctl fields. The probe is the original little-endian block. */
struct cvg1_status_v1 {
    __u32 abi;
    __u32 state;
    __u8 probe[32];
};

struct cvg1_submit_v1 {
    __u32 abi;
    __u32 bytes;
    __aligned_u64 rgba; /* Userspace address, input overwritten only on success. */
};

#define CVG1_STATUS_V1 _IOR(0xc7, 0x01, struct cvg1_status_v1)
#define CVG1_SUBMIT_V1 _IOW(0xc7, 0x02, struct cvg1_submit_v1)
#endif
