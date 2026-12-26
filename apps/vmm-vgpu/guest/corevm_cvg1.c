// SPDX-License-Identifier: GPL-2.0
/* Experimental Linux guest only. No automatic PCI or virtio module alias. */
#include <linux/compat.h>
#include <linux/delay.h>
#include <linux/kref.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/pci.h>
#include <linux/virtio.h>
#include <linux/virtio_config.h>
#include <linux/virtio_ids.h>
#include "cvg1_wire.h"

struct cvg1 {
    struct kref refs;
    struct mutex lock;
    struct virtio_device *dev;
    struct virtqueue *vq;
    struct miscdevice misc;
    char name[48];
    u8 *out, *in;
    unsigned long sequence;
    bool failed, removing;
};

static void cvg1_free(struct kref *ref)
{
    struct cvg1 *c = container_of(ref, struct cvg1, refs);
    kfree_sensitive(c->out);
    kfree_sensitive(c->in);
    kfree(c);
}

#include "cvg1_diag.h"
#include "cvg1_io.h"

static const struct file_operations cvg1_ops = {
    .owner = THIS_MODULE,
    .open = cvg1_open,
    .release = cvg1_release,
    .unlocked_ioctl = cvg1_ioctl,
#ifdef CONFIG_COMPAT
    .compat_ioctl = compat_ptr_ioctl,
#endif
};

/* One diagnostic device in the lab. Expose only a fixed code, never raw
 * configuration, kernel errors or strings. No module argument can set it. */
static int cvg1_get_code(char *buf, const struct kernel_param *kp)
{
    return sysfs_emit(buf, "%u\n", READ_ONCE(probe_code));
}
static const struct kernel_param_ops cvg1_code_ops = {
    .get = cvg1_get_code,
};
module_param_cb(probe_code, &cvg1_code_ops, NULL, 0444);
MODULE_PARM_DESC(probe_code, "Last CVG1 guest probe result");

#include "cvg1_probe.h"

static const struct virtio_device_id cvg1_ids[] = {
    { VIRTIO_ID_GPU, VIRTIO_DEV_ANY_ID }, { 0 }
};
static const unsigned int cvg1_features[] = { CVG1_FEATURE };
static struct virtio_driver cvg1_driver = {
    .driver.name = "corevm_cvg1",
    .driver.owner = THIS_MODULE,
    .id_table = cvg1_ids,
    .feature_table = cvg1_features,
    .feature_table_size = ARRAY_SIZE(cvg1_features),
    .probe = cvg1_probe,
    .remove = cvg1_remove,
};
module_virtio_driver(cvg1_driver);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("CoreVM CVG1 guest control queue test driver");
