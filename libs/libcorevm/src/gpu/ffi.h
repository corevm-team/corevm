#ifndef COREVM_GPU_FFI_H
#define COREVM_GPU_FFI_H
/* Linux, libcorevm with feature linux. Host setup only.
 * Exclude ALL concurrent VM registry operations, vCPU execution, start and
 * destruction while calling a VM function. This ABI does not provide a lock.
 */
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif

enum corevm_gpu_result {
    COREVM_GPU_ATTACHED = 0,
    COREVM_GPU_INVALID_HANDLE = -1,
    COREVM_GPU_STALE_GENERATION = -2,
    COREVM_GPU_MISSING_DEVICE = -3,
    COREVM_GPU_INCOMPLETE_SETUP = -4,
    COREVM_GPU_BUSY = -5,
    COREVM_GPU_COMPLETION_UNKNOWN = -6,
    COREVM_GPU_INVALID_FD = -7,
    COREVM_GPU_WRONG_SOCKET = -8,
    COREVM_GPU_WRONG_PEER = -9,
    COREVM_GPU_DISCONNECTED = -10,
    COREVM_GPU_TIMEOUT = -11,
    COREVM_GPU_PROTOCOL = -12,
    COREVM_GPU_IO = -13,
    COREVM_GPU_UNCONFIRMED = -14,
    COREVM_GPU_BLOCKING_FD = -15,
    COREVM_GPU_INVALID_BUDGET = -16,
    COREVM_GPU_DUPLICATE_VM = -17,
    COREVM_GPU_WEIGHT_EXCEEDED = -18,
    COREVM_GPU_POOL_EXCEEDED = -19,
    COREVM_GPU_LIMIT_EXCEEDED = -20,
    COREVM_GPU_OVERFLOW = -21
};

struct corevm_gpu_budget {
    uint64_t handle, generation, limit_bytes;
    uint32_t percent, mode; /* 0 weighted, 1 cap */
};
/* Validate 1..32 records together, separate input/output buffers.
 * On zero append each private absolute socket path to its NUL-terminated
 * prefix. No shell. Failure leaves output untouched. This reserves nothing.
 * Use a new worker plan and new listeners when VM generations change. */
int32_t corevm_gpu_cvg1_plan(uint64_t capacity, const struct corevm_gpu_budget *budgets,
                            size_t count, char (*out)[96]);

/* Capture once at creation. Zero is invalid. Never refresh a stale handle. */
uint64_t corevm_gpu_vm_generation(uint64_t handle);

/* After standard devices, AHCI/MMIO router and VirtIO GPU setup, before
 * feature negotiation. Borrow a dedicated, authenticated nonblocking Unix
 * stream from the trusted per-VM broker. No other readers/writers/aliases.
 * The broker owns fd and must close it after return even on failure. Do not
 * call shutdown on success. A full CVG1 transaction is charged to the session.
 * The call may wait up to five seconds for the reply. Zero confirms the
 * transport only. Arrange BSP polling before starting. Never retry a failed
 * connection or fall back to a VM without the requested GPU.
 */
int32_t corevm_gpu_cvg1_attach(uint64_t handle, uint64_t generation,
                               int fd, int32_t worker_pid);

/* Abandoned start after attach. Only for the original binding during
 * exclusive initialization. Always destroy failed VMs, including on Busy. */
int32_t corevm_gpu_cvg1_abort_prestart(uint64_t handle, uint64_t generation);
#ifdef __cplusplus
}
#endif
#endif
