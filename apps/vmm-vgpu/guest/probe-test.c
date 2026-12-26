// SPDX-License-Identifier: GPL-2.0
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <linux/virtio_config.h>
#include <stdio.h>
#include <string.h>
#include "cvg1_wire.h"

typedef uint8_t u8;
struct pci_dev { unsigned vendor, device; };
struct virtio_device;
struct config { unsigned (*get_status)(struct virtio_device *); void (*del_vqs)(struct virtio_device *); };
struct virtio_device {
    struct { struct pci_dev *parent; } dev;
    struct config *config;
    int index;
    uint64_t features;
    unsigned status;
    u8 bytes[32];
    void *priv;
};
static unsigned reads;
static unsigned status(struct virtio_device *d) { return d->status; }
static void virtio_cread_bytes(struct virtio_device *d, unsigned off, u8 *p, size_t n)
{
    assert(off == 0x10 && n == 32);
    ++reads;
    memcpy(p, d->bytes, n);
}
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x,v) ((x) = (v))
#define dev_is_pci(p) ((p) != NULL)
#define to_pci_dev(p) (p)
#define virtio_has_feature(d,n) ((d)->features & (1ULL << (n)))
#define cmpxchg(p,a,b) __sync_val_compare_and_swap(p,a,b)

#include "cvg1_diag.h"

/* Debian modern PCI transport. Linux accepts the requested device bit
 * and VERSION_1, leaving the offered EDID bit unselected. */
struct miscdevice {
    unsigned minor, mode;
    const char *name;
    void *parent;
    const void *fops;
};
struct cvg1 {
    unsigned refs, lock;
    struct virtio_device *dev;
    void *vq;
    struct miscdevice misc;
    char name[48];
    u8 *out, *in;
};
static int cvg1_ops, registration;
static unsigned queues, resets, deletes, frees;
static void *virtio_find_single_vq(struct virtio_device *d, void *callback, const char *name)
{
    assert(d->status == 0x0b && !callback && !strcmp(name, "controlq"));
    assert(probe_code == 2);
    ++queues;
    return &queues;
}
static void virtio_device_ready(struct virtio_device *d)
{
    assert(d->priv && queues == 1 && d->status == 0x0b);
    d->status |= VIRTIO_CONFIG_S_DRIVER_OK;
}
static int misc_register(struct miscdevice *misc)
{
    struct virtio_device *d = misc->parent;
    assert(d->status == 0x0f && probe_code == 2);
    assert(!strcmp(misc->name, "cvg1-virtio3"));
    return registration;
}
static void virtio_reset_device(struct virtio_device *d)
{
    assert(d->status == 0x0f && probe_code == 30);
    d->status = 0;
    ++resets;
}
static void del_vqs(struct virtio_device *d)
{
    assert(resets == 1 && d->status == 0 && d->priv);
    ++deletes;
}
static void dispose(struct cvg1 *c)
{
    free(c->out);
    free(c->in);
    free(c);
    ++frees;
}
#define kzalloc(n,gfp) calloc(1,n)
#define kmalloc(n,gfp) malloc(n)
#define kref_init(r) (*(r)=1)
#define mutex_init(m) (*(m)=0)
#define kref_put(r,fn) dispose(c)
#define IS_ERR(p) (!(p))
#define PTR_ERR(p) (-EIO)
#define dev_name(d) "virtio3"
#define MISC_DYNAMIC_MINOR 255
#include "cvg1_probe.h"

static void linux_probe(struct virtio_device *d)
{
    uint64_t offered = UINT64_C(0x100800002);
    d->features = offered & ((1ULL << CVG1_FEATURE) | (1ULL << VIRTIO_F_VERSION_1));
    assert(d->features == UINT64_C(0x100800000));
    d->status = VIRTIO_CONFIG_S_ACKNOWLEDGE | VIRTIO_CONFIG_S_DRIVER;
    d->status |= VIRTIO_CONFIG_S_FEATURES_OK;
    probe_code = 1; /* Previous bind must not mask this failed registration. */
    registration = -EBUSY;
    assert(cvg1_probe(d) == -EBUSY);
    assert(probe_code == 30 && !d->priv && !d->status);
    assert(queues == 1 && resets == 1 && deletes == 1 && frees == 1);

    struct pci_dev other = {0x1af4, 0x1000};
    struct virtio_device unrelated = {.dev.parent=&other};
    assert(cvg1_probe(&unrelated) == -ENODEV);
    assert(probe_code == 30);

    puts("PASS offer/accept, FEATURES_OK -> DRIVER_OK and misc rollback");
}

static void retry(struct virtio_device *d)
{
    struct virtio_device unrelated = {0};
    struct pci_dev other_pci = {0x1af4, 0x1050};
    struct virtio_device other = {.dev.parent=&other_pci, .index=4};
    queues = 0;
    registration = 0;
    d->status = 3;
    assert(cvg1_probe(d) == -EPROTO && probe_code == 14);
    assert(cvg1_probe(&unrelated) == -ENODEV && probe_code == 14);
    assert(cvg1_probe(&other) == -ENODEV);
    assert(probe_code == 14);
    /* Interleave a different device's failure between begin and completion. */
    cvg1_begin_probe(d);
    assert(probe_code == 2);
    assert(cvg1_probe(&other) == -ENODEV && probe_code == 2);
    assert(cvg1_queue_error(d, -ENOSPC) == -ENOSPC && probe_code == 23);
    d->status = 0x0b;
    assert(!cvg1_probe(d));
    assert(probe_code == 1 && d->priv && d->status == 0x0f);
    assert(cvg1_probe(&unrelated) == -ENODEV && probe_code == 1);
    assert(cvg1_probe(&other) == -ENODEV && probe_code == 1);
    cvg1_end_binding(&other);
    assert(probe_code == 1 && probe_owner == d->index);
    cvg1_end_binding(d);
    assert(!probe_code && probe_owner == -1);
    assert(cvg1_probe(&other) == -ENODEV && probe_code == 12);
    assert(probe_owner == other.index);
    dispose(d->priv);
    d->priv = NULL;
    puts("PASS retry and unrelated device diagnostics");
}

int main(void)
{
    struct config cfg = {status, del_vqs};
    struct pci_dev pci = {0x1af4, 0};
    struct virtio_device d = {.config=&cfg};
    assert(cvg1_negotiate(&d) == -ENODEV && probe_code == 10);
    probe_code = 0;
    d.dev.parent = &pci;
    assert(cvg1_negotiate(&d) == -ENODEV && probe_code == 11);
    pci.device = 0x1050;
    assert(cvg1_negotiate(&d) == -ENODEV && probe_code == 12);
    d.features = 1ULL << 23;
    assert(cvg1_negotiate(&d) == -ENODEV && probe_code == 13);
    d.features |= 1ULL << 32;
    for (d.status=0; d.status<256; ++d.status)
        if (d.status != 11)
            assert(cvg1_negotiate(&d) == -EPROTO && probe_code == 14);
    assert(!reads);
    d.status = 11;
    assert(cvg1_negotiate(&d) == -ENODEV && probe_code == 15);
    memcpy(d.bytes, cvg1_probe_v1, 32);
    for (unsigned i=0; i<32; ++i) {
        d.bytes[i] ^= 1;
        assert(cvg1_negotiate(&d) == -ENODEV && probe_code == 16);
        d.bytes[i] ^= 1;
    }
    assert(!cvg1_negotiate(&d) && reads == 34);
    const int errors[] = {EINVAL, ENOENT, ENOMEM, ENOSPC, EBUSY, ENODEV, EIO};
    for (unsigned i=0; i<7; ++i)
        assert(cvg1_queue_error(&d, -errors[i]) == -errors[i] && probe_code == 20+i);
    linux_probe(&d);
    retry(&d);
    puts("PASS PCI, features, all status bytes, config block and controlq codes");
}
