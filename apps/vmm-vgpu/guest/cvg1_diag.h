// SPDX-License-Identifier: GPL-2.0
/* The read-only module parameter describes one lab target. Linux serializes
 * probe/remove for each virtio device. Other devices can probe concurrently.
 * Never retain a device pointer after a failed probe. */
static int probe_owner = -1;
static unsigned int probe_code;

static void cvg1_report(struct virtio_device *dev, unsigned int code)
{
    if (READ_ONCE(probe_owner) == dev->index)
        WRITE_ONCE(probe_code, code);
}

static void cvg1_begin_probe(struct virtio_device *dev)
{
    /* Keep a failed target's diagnosis through retries on this device. */
    cmpxchg(&probe_owner, -1, dev->index);
    cvg1_report(dev, 2);
}

static void cvg1_end_binding(struct virtio_device *dev)
{
    if (READ_ONCE(probe_owner) == dev->index) {
        WRITE_ONCE(probe_code, 0);
        /* Publish the cleared result before another probe claims the slot. */
        cmpxchg(&probe_owner, dev->index, -1);
    }
}
