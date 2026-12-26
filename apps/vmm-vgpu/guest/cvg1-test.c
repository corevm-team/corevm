/* Standalone Linux guest smoke test for the CoreVM CVG1 misc device. */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>
#include "cvg1_wire.h"

_Static_assert(sizeof(struct cvg1_status_v1) == 40, "status v1");
_Static_assert(sizeof(struct cvg1_submit_v1) == 16, "submit v1");
_Static_assert(offsetof(struct cvg1_status_v1, probe) == 8, "probe offset");
_Static_assert(offsetof(struct cvg1_submit_v1, rgba) == 8, "address offset");
_Static_assert(_IOC_SIZE(CVG1_STATUS_V1) == 40 && _IOC_SIZE(CVG1_SUBMIT_V1) == 16, "ioctl sizes");
_Static_assert(CVG1_OUT == 16412 && CVG1_IN == 16408, "controlq lengths");

static void fill(unsigned char *pixels, unsigned frame)
{
    for (unsigned i = 0; i < 4096; ++i) {
        pixels[4*i] = i % 64 + frame;
        pixels[4*i+1] = i / 64 + frame * 97;
        pixels[4*i+2] = i * 7 + frame * 53;
        pixels[4*i+3] = i * 17 + frame * 11;
    }
}

static int verify(const unsigned char *pixels, unsigned frame)
{
    unsigned char original[CVG1_RGBA_BYTES];
    fill(original, frame);
    for (unsigned i = 0; i < sizeof(original); ++i)
        if (pixels[i] != (original[i] ^ (i % 4 == 3 ? 0 : 255)))
            return -1;
    return 0;
}

static int check_status(int fd)
{
    struct cvg1_status_v1 status = {0};
    if (ioctl(fd, CVG1_STATUS_V1, &status) < 0) {
        perror("CVG1_STATUS_V1");
        return 1;
    }
    if (status.abi != CVG1_ABI_V1 || status.state != CVG1_READY ||
        cvg1_probe_state(status.probe) != CVG1_READY) {
        fprintf(stderr, "CVG1 unavailable reason=%s abi=%u state=%u\n",
            status.abi != CVG1_ABI_V1 ? "IncompatibleABI" :
            status.state == CVG1_WORKER_UNAVAILABLE ? "WorkerUnavailable" :
            status.state == CVG1_SESSION_FAILED ? "SessionFailed" : "InvalidProbe",
            status.abi, status.state);
        return 1;
    }
    return 0;
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "usage: cvg1-test /dev/cvg1-virtioN\n");
        return 2;
    }
    int fd = open(argv[1], O_RDWR | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) {
        perror("CVG1 device");
        return 1;
    }
    if (check_status(fd))
        return 1;
    for (unsigned frame = 0; frame < 2; ++frame) {
        /* Drop the first open file description before the successor submits. */
        if (frame == 1) {
            if (close(fd) < 0) {
                perror("CVG1 close");
                return 1;
            }
            fd = open(argv[1], O_RDWR | O_CLOEXEC | O_NOFOLLOW);
            if (fd < 0) {
                perror("CVG1 reopen");
                return 1;
            }
            if (check_status(fd))
                return 1;
        }
        unsigned char pixels[CVG1_RGBA_BYTES];
        fill(pixels, frame);
        struct cvg1_submit_v1 job = {
            .abi = CVG1_ABI_V1, .bytes = sizeof(pixels), .rgba = (uintptr_t)pixels
        };
        if (ioctl(fd, CVG1_SUBMIT_V1, &job) < 0) {
            perror("CVG1_SUBMIT_V1");
            return 1;
        }
        if (check_status(fd))
            return 1;
        if (verify(pixels, frame)) {
            fprintf(stderr, "CVG1 invalid pixels frame=%u\n", frame);
            return 1;
        }
        printf("CVG1 verified frame=%u bytes=%zu\n", frame, sizeof(pixels));
    }
    close(fd);
    return 0;
}
