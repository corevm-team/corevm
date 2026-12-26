// SPDX-License-Identifier: GPL-2.0
/* Run the driver's open, release, ioctl and transfer with a local fake ring. */
#include <assert.h>
#include <errno.h>
#include <linux/virtio_config.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include "cvg1_wire.h"

typedef uint8_t u8;
struct file { void *private_data; };
struct inode;
struct scatterlist { void *data; unsigned size; };
struct virtio_device;
struct config {
    unsigned (*get_status)(struct virtio_device *);
    void (*del_vqs)(struct virtio_device *);
};
struct virtio_device { int index; void *priv; struct config *config; unsigned status; };
enum race { NORMAL, REMOVE_PENDING, REMOVE_REPLY, REMOVE_COPY, RESET_PENDING, RESET_REPLY };
struct ring {
    void *cookie, *reply;
    bool timeout, reset, deleted;
    enum race race;
    struct virtio_device *dev;
    unsigned polls, detached;
};
struct cvg1 {
    int refs, misc;
    pthread_mutex_t lock;
    struct virtio_device *dev;
    bool failed, removing;
    unsigned long sequence;
    struct ring *vq;
    u8 *out, *in;
};
#define __user
#define ERESTARTSYS 512
#define GFP_KERNEL 0
#define HZ 1
#define container_of(p,t,m) ((t *)((char *)(p) - offsetof(t,m)))
#define kref_get(p) (++*(p))
#define kref_put(p,fn) assert(--*(p) >= 0)
#define nonseekable_open(i,f) 0
#define mutex_lock_interruptible pthread_mutex_lock
#define mutex_lock(p) assert(!pthread_mutex_lock(p))
#define mutex_unlock(p) assert(!pthread_mutex_unlock(p))
#define WRITE_ONCE(x,v) __atomic_store_n(&(x),v,__ATOMIC_RELEASE)
#define READ_ONCE(x) __atomic_load_n(&(x),__ATOMIC_ACQUIRE)
#define u64_to_user_ptr(x) ((void *)(uintptr_t)(x))
#define copy_from_user(d,s,n) (memcpy(d,s,n),0)

#define sg_init_one(s,p,n) (*(s) = (struct scatterlist){p,n})
#define virtqueue_kick(q) true
#define virtqueue_is_broken(q) false
#define time_after_eq(a,b) ((a) >= (b))
#define usleep_range(a,b) (++jiffies)
static unsigned long jiffies;
static pthread_barrier_t pending, deregistered;
static bool remove_on_copy;
static int copy_to_user(void *dst, const void *src, size_t n)
{
    if (remove_on_copy) {
        remove_on_copy = false;
        pthread_barrier_wait(&pending);
        pthread_barrier_wait(&deregistered);
    }
    memcpy(dst, src, n);
    return 0;
}
static unsigned get_status(struct virtio_device *dev) { return dev->status; }
#define virtio_cread_bytes(d,o,b,n) memcpy(b,cvg1_probe_v1,n)
#define virtio_cread32(d,o) 1
static void misc_deregister(int *misc)
{
    pthread_barrier_wait(&deregistered);
}
static void virtio_reset_device(struct virtio_device *dev)
{
    struct cvg1 *c = dev->priv;
    assert(!c->dev && !c->vq->deleted);
    dev->status = 0;
    c->vq->reset = true;
}
static void *virtqueue_detach_unused_buf(struct ring *q)
{
    assert(q->reset && !q->deleted);
    void *cookie = q->cookie;
    if (cookie) ++q->detached;
    q->cookie = NULL;
    return cookie;
}
static void del_vqs(struct virtio_device *dev)
{
    struct cvg1 *c = dev->priv;
    assert(c->vq->reset && !c->vq->cookie && !c->vq->deleted);
    c->vq->deleted = true;
}
static struct config ops = {get_status, del_vqs};
static int virtqueue_add_sgs(struct ring *q, struct scatterlist **sg,
                             int out, int in, void *cookie, int flags)
{
    assert(cookie && out == 1 && in == 1);
    assert(sg[0]->size == CVG1_OUT && sg[1]->size == CVG1_IN);
    q->cookie = cookie;
    u8 *p = sg[1]->data;
    p[0] = 1;
    p[1] = 0xc1;
    memset(p + 24, 0xab, CVG1_RGBA_BYTES);
    return 0;
}
static void *virtqueue_get_buf(struct ring *q, unsigned *used)
{
    assert(!q->deleted);
    ++q->polls;
    if (q->race == REMOVE_PENDING || q->race == REMOVE_REPLY) {
        assert(q->polls == 1);
        pthread_barrier_wait(&pending);
        pthread_barrier_wait(&deregistered);
        if (q->race == REMOVE_PENDING) return NULL;
    }
    if (q->race == RESET_REPLY || q->race == RESET_PENDING) {
        q->dev->status = 0;
        if (q->race == RESET_PENDING) return NULL;
    }
    if (q->race != NORMAL) {
        void *late = q->cookie;
        q->cookie = NULL;
        *used = CVG1_IN;
        return late;
    }
    *used = CVG1_IN;
    return q->timeout ? NULL : q->reply ? q->reply : q->cookie;
}
#define cmpxchg(p,a,b) __sync_val_compare_and_swap(p,a,b)
#include "cvg1_diag.h"
#include "cvg1_io.h"

static void scenario(bool stale, bool timeout, bool exhausted)
{
    struct ring ring = {0};
    u8 out[CVG1_OUT], in[CVG1_IN], pixels[CVG1_RGBA_BYTES] = {0};
    struct virtio_device dev = { .config=&ops, .status=15 };
    struct cvg1 c = { .lock=PTHREAD_MUTEX_INITIALIZER, .refs=1, .dev=&dev, .vq=&ring, .out=out, .in=in };
    struct file f = {&c.misc};
    struct cvg1_submit_v1 job = {1, sizeof(pixels), (uintptr_t)pixels};
    assert(!cvg1_open(NULL, &f) && c.refs == 2);
    ring.timeout = timeout;
    assert(cvg1_ioctl(&f, CVG1_SUBMIT_V1, (unsigned long)&job) ==
           (timeout ? -ETIMEDOUT : 0));
    assert(pixels[0] == (timeout ? 0 : 0xab));
    void *old = ring.cookie;
    assert(!cvg1_release(NULL, &f) && c.refs == 1);
    /* Reuse even the same file storage. A well-formed old reply must fail. */
    f.private_data = &c.misc;
    assert(!cvg1_open(NULL, &f) && c.refs == 2);
    ring.timeout = false;
    ring.reply = stale || timeout ? old : NULL;
    if (exhausted) c.sequence = ~0UL;
    memset(pixels, 0x55, sizeof(pixels));
    int expected = timeout ? -ENODEV : exhausted ? -EOVERFLOW : stale ? -EIO : 0;
    assert(cvg1_ioctl(&f, CVG1_SUBMIT_V1, (unsigned long)&job) == expected);
    assert((ring.cookie == old) == (timeout || exhausted));
    for (unsigned i=0; i<sizeof(pixels); ++i)
        assert(pixels[i] == (expected ? 0x55 : 0xab));
    if (expected)
        assert(cvg1_ioctl(&f, CVG1_SUBMIT_V1, (unsigned long)&job) == -ENODEV);
    assert(!cvg1_release(NULL, &f) && c.refs == 1);
    assert(!pthread_mutex_destroy(&c.lock));
}
static void *remove_thread(void *arg)
{
    pthread_barrier_wait(&pending);
    cvg1_remove(arg);
    return NULL;
}

static void removal(enum race race)
{
    struct virtio_device dev = { .config=&ops, .status=15 };
    struct ring ring = { .race=race, .dev=&dev };
    u8 out[CVG1_OUT], in[CVG1_IN], pixels[CVG1_RGBA_BYTES] = {0};
    struct cvg1 c = { .lock=PTHREAD_MUTEX_INITIALIZER, .refs=1, .dev=&dev,
                      .vq=&ring, .out=out, .in=in };
    dev.priv = &c;
    cvg1_begin_probe(&dev);
    cvg1_report(&dev, 1);
    struct file f = {&c.misc};
    struct cvg1_submit_v1 job = {1, sizeof(pixels), (uintptr_t)pixels};
    struct cvg1_status_v1 status;
    pthread_t thread;
    bool reset = race == RESET_REPLY || race == RESET_PENDING;
    remove_on_copy = race == REMOVE_COPY;
    assert(!cvg1_open(NULL, &f) && c.refs == 2);
    assert(!pthread_barrier_init(&pending, NULL, 2));
    assert(!pthread_barrier_init(&deregistered, NULL, reset ? 1 : 2));
    if (!reset)
        assert(!pthread_create(&thread, NULL, remove_thread, &dev));
    long rc = cvg1_ioctl(&f, CVG1_SUBMIT_V1, (unsigned long)&job);
    if (reset) {
        assert(rc == -EIO && c.failed);
        dev.status = 15;
        assert(cvg1_ioctl(&f, CVG1_SUBMIT_V1, (unsigned long)&job) == -ENODEV);
        cvg1_remove(&dev);
    } else {
        assert(!pthread_join(thread, NULL));
        assert(rc == -ENODEV);
    }
    assert(!probe_code && probe_owner == -1);
    assert(ring.polls == 1 && ring.deleted && !dev.priv && c.refs == 1);
    assert(ring.detached == (race == REMOVE_PENDING || race == RESET_PENDING));
    /* A copy already in progress may touch userspace but cannot report success. */
    for (unsigned i=0; i<sizeof(pixels); ++i)
        assert(pixels[i] == (race == REMOVE_COPY ? 0xab : 0));
    struct file rejected = {&c.misc};
    assert(cvg1_open(NULL, &rejected) == -ENODEV && c.refs == 1);
    assert(cvg1_ioctl(&f, CVG1_STATUS_V1, (unsigned long)&status) == -ENODEV);
    assert(cvg1_ioctl(&f, CVG1_SUBMIT_V1, (unsigned long)&job) == -ENODEV);
    assert(!cvg1_release(NULL, &f) && !c.refs);
    assert(!pthread_barrier_destroy(&pending));
    assert(!pthread_barrier_destroy(&deregistered));
    assert(!pthread_mutex_destroy(&c.lock));
}
static void runtime_status(void)
{
    struct virtio_device dev = { .config=&ops };
    struct cvg1 c = { .dev=&dev };
    u8 block[32];
    unsigned ready = VIRTIO_CONFIG_S_ACKNOWLEDGE | VIRTIO_CONFIG_S_DRIVER |
                     VIRTIO_CONFIG_S_FEATURES_OK | VIRTIO_CONFIG_S_DRIVER_OK;
    for (dev.status=0; dev.status<256; ++dev.status)
        assert(cvg1_state(&c, block) == (dev.status == ready ?
               CVG1_READY : CVG1_WORKER_UNAVAILABLE));
    puts("PASS runtime status including FAILED and NEEDS_RESET");
}
int main(void)
{
    runtime_status();
    removal(REMOVE_REPLY);
    removal(REMOVE_PENDING);
    removal(REMOVE_COPY);
    removal(RESET_PENDING);
    removal(RESET_REPLY);
    puts("PASS remove pending/late/copy and reset pending/late");
    scenario(false, false, false);
    scenario(true, false, false);
    scenario(false, true, false);
    scenario(false, false, true);
    puts("PASS close/reopen, stale completion, timeout, cookie exhaustion");
}
