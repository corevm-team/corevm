// SPDX-License-Identifier: GPL-2.0
/* Shared with the mock queue test. */
static unsigned int cvg1_state(struct cvg1 *c, u8 *block)
{
    if (c->failed)
        return CVG1_SESSION_FAILED;
    if (c->dev->config->get_status(c->dev) != 0x0f)
        return CVG1_WORKER_UNAVAILABLE;
    virtio_cread_bytes(c->dev, 0x10, block, 32);
    if (cvg1_probe_state(block) != CVG1_READY)
        return cvg1_probe_state(block);
    return virtio_cread32(c->dev, 0x0c) == 1 ?
        CVG1_READY : CVG1_WORKER_UNAVAILABLE;
}

static int cvg1_open(struct inode *inode, struct file *file)
{
    struct cvg1 *c = container_of(file->private_data, struct cvg1, misc);
    if (READ_ONCE(c->removing))
        return -ENODEV;
    kref_get(&c->refs);
    file->private_data = c;
    return nonseekable_open(inode, file);
}

static int cvg1_release(struct inode *inode, struct file *file)
{
    struct cvg1 *c = file->private_data;
    kref_put(&c->refs, cvg1_free);
    return 0;
}

/* Serialized, one token. Buffers belong to the device until used or reset. */
static int cvg1_transfer(struct cvg1 *c, void __user *pixels)
{
    struct scatterlist out, in, *sgs[] = { &out, &in };
    unsigned long deadline;
    unsigned int used;
    u8 block[32];
    void *token, *cookie;
    int err;

    /* The ioctl holds the open file and device mutex through completion.
     * Never recycle a queue cookie on close/reopen, even if the fd repeats.
     * virtio_ring stores this opaque value locally and never dereferences it. */
    if (c->sequence == ~0UL) {
        c->failed = true;
        return -EOVERFLOW;
    }
    cookie = (void *)++c->sequence;
    cvg1_prepare(c->out);
    if (copy_from_user(c->out + CVG1_HEADER + 4, pixels, CVG1_RGBA_BYTES))
        return -EFAULT;
    memset(c->in, 0, CVG1_IN);
    sg_init_one(&out, c->out, CVG1_OUT);
    sg_init_one(&in, c->in, CVG1_IN);
    if (READ_ONCE(c->removing))
        return -ENODEV;
    err = virtqueue_add_sgs(c->vq, sgs, 1, 1, cookie, GFP_KERNEL);
    if (err)
        return err;
    deadline = jiffies + 6 * HZ;
    if (!virtqueue_kick(c->vq))
        goto lost;
    while (!(token = virtqueue_get_buf(c->vq, &used))) {
        if (READ_ONCE(c->removing))
            return -ENODEV;
        if (virtqueue_is_broken(c->vq) ||
            c->dev->config->get_status(c->dev) != 0x0f)
            goto lost;
        if (time_after_eq(jiffies, deadline)) {
            c->failed = true;
            return -ETIMEDOUT;
        }
        usleep_range(200, 500);
    }
    if (READ_ONCE(c->removing))
        return -ENODEV;
    if (token != cookie)
        goto lost;
    err = cvg1_result(c->in, used);
    if (err) {
        c->failed = true;
        return err;
    }
    if (cvg1_state(c, block) != CVG1_READY)
        goto lost;
    if (READ_ONCE(c->removing))
        return -ENODEV;
    if (copy_to_user(pixels, c->in + CVG1_HEADER, CVG1_RGBA_BYTES))
        return -EFAULT;
    return 0;
lost:
    c->failed = true;
    return -EIO;
}

static long cvg1_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
    struct cvg1 *c = file->private_data;
    void __user *user = (void __user *)arg;
    struct cvg1_status_v1 status = { .abi = CVG1_ABI_V1 };
    struct cvg1_submit_v1 job;
    long err = -ENODEV;

    if (cmd != CVG1_STATUS_V1 && cmd != CVG1_SUBMIT_V1)
        return -ENOTTY;
    if (mutex_lock_interruptible(&c->lock))
        return -ERESTARTSYS;
    if (!c->dev || READ_ONCE(c->removing))
        goto done;
    status.state = cvg1_state(c, status.probe);
    if (status.state != CVG1_READY)
        c->failed = true;
    if (cmd == CVG1_STATUS_V1) {
        err = copy_to_user(user, &status, sizeof(status)) ? -EFAULT : 0;
    } else if (status.state != CVG1_READY) {
        err = -ENODEV;
    } else if (copy_from_user(&job, user, sizeof(job))) {
        err = -EFAULT;
    } else if (job.abi != CVG1_ABI_V1 || job.bytes != CVG1_RGBA_BYTES) {
        err = -EINVAL;
    } else {
        err = cvg1_transfer(c, u64_to_user_ptr(job.rgba));
    }
done:
    /* A user copy can sleep while removal starts. Never acknowledge it. */
    if (READ_ONCE(c->removing))
        err = -ENODEV;
    mutex_unlock(&c->lock);
    return err;
}

static void cvg1_remove(struct virtio_device *dev)
{
    struct cvg1 *c = dev->priv;
    /* Publish cancellation before waiting for a polling ioctl. Only the
     * mutex owner can touch the ring, reset it or reclaim pending DMA. */
    WRITE_ONCE(c->removing, true);
    cvg1_end_binding(dev);
    misc_deregister(&c->misc);
    mutex_lock(&c->lock);
    c->dev = NULL;
    virtio_reset_device(dev);
    while (virtqueue_detach_unused_buf(c->vq))
        ;
    dev->config->del_vqs(dev);
    dev->priv = NULL;
    mutex_unlock(&c->lock);
    kref_put(&c->refs, cvg1_free);
}
