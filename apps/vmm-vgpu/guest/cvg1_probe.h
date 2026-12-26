// SPDX-License-Identifier: GPL-2.0
/* Fixed diagnostic codes for the isolated guest. Preserve Linux errno. */
static int cvg1_probe_error(struct virtio_device *dev, unsigned int code, int err)
{
    cvg1_report(dev, code);
    return err;
}

static int cvg1_negotiate(struct virtio_device *dev)
{
    struct pci_dev *pci;
    u8 block[32];

    /* The lab permits one matching PCI function. Other virtio GPU probes
     * may report their first mismatch only before our target is seen. */
    if (!dev->dev.parent || !dev_is_pci(dev->dev.parent)) {
        cmpxchg(&probe_code, 0U, 10U);
        return -ENODEV;
    }
    pci = to_pci_dev(dev->dev.parent);
    if (pci->vendor != 0x1af4 || pci->device != 0x1050) {
        cmpxchg(&probe_code, 0U, 11U);
        return -ENODEV;
    }
    cvg1_begin_probe(dev);
    if (!virtio_has_feature(dev, CVG1_FEATURE))
        return cvg1_probe_error(dev, 12, -ENODEV);
    if (!virtio_has_feature(dev, VIRTIO_F_VERSION_1))
        return cvg1_probe_error(dev, 13, -ENODEV);
    if (dev->config->get_status(dev) != 0x0b)
        return cvg1_probe_error(dev, 14, -EPROTO);
    virtio_cread_bytes(dev, 0x10, block, sizeof(block));
    switch (cvg1_probe_state(block)) {
    case CVG1_READY:
        return 0;
    case CVG1_WORKER_UNAVAILABLE:
        return cvg1_probe_error(dev, 15, -ENODEV);
    default:
        return cvg1_probe_error(dev, 16, -ENODEV);
    }
}

static int cvg1_queue_error(struct virtio_device *dev, int err)
{
    switch (err) {
    case -EINVAL: return cvg1_probe_error(dev, 20, err);
    case -ENOENT: return cvg1_probe_error(dev, 21, err);
    case -ENOMEM: return cvg1_probe_error(dev, 22, err);
    case -ENOSPC: return cvg1_probe_error(dev, 23, err);
    case -EBUSY:  return cvg1_probe_error(dev, 24, err);
    case -ENODEV: return cvg1_probe_error(dev, 25, err);
    default:      return cvg1_probe_error(dev, 26, err);
    }
}

static int cvg1_probe(struct virtio_device *dev)
{
    struct cvg1 *c;
    int err;

    err = cvg1_negotiate(dev);
    if (err)
        return err;
    c = kzalloc(sizeof(*c), GFP_KERNEL);
    if (!c)
        return cvg1_probe_error(dev, 17, -ENOMEM);
    kref_init(&c->refs);
    mutex_init(&c->lock);
    c->dev = dev;
    c->out = kmalloc(CVG1_OUT, GFP_KERNEL);
    c->in = kmalloc(CVG1_IN, GFP_KERNEL);
    if (!c->out || !c->in) {
        err = cvg1_probe_error(dev, 17, -ENOMEM);
        goto free;
    }
    c->vq = virtio_find_single_vq(dev, NULL, "controlq");
    if (IS_ERR(c->vq)) {
        err = cvg1_queue_error(dev, PTR_ERR(c->vq));
        goto free;
    }
    dev->priv = c;
    virtio_device_ready(dev);
    snprintf(c->name, sizeof(c->name), "cvg1-%s", dev_name(&dev->dev));
    c->misc.minor = MISC_DYNAMIC_MINOR;
    c->misc.name = c->name;
    c->misc.mode = 0600;
    c->misc.parent = &dev->dev;
    c->misc.fops = &cvg1_ops;
    err = misc_register(&c->misc);
    if (!err) {
        cvg1_report(dev, 1);
        return 0;
    }
    cvg1_probe_error(dev, 30, err);
    virtio_reset_device(dev);
    dev->config->del_vqs(dev);
    dev->priv = NULL;
free:
    kref_put(&c->refs, cvg1_free);
    return err;
}
