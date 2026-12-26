// Guest only. Carry Ethernet frames over virtio-serial when host networking
// is unavailable. Each record fits in one atomic FIFO write.
#include <fcntl.h>
#include <linux/if.h>
#include <linux/if_tun.h>
#include <poll.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

static int transfer(int fd, char *buf, int n, int send) {
    while (n > 0) {
        int count = send ? write(fd, buf, n) : read(fd, buf, n);
        if (count <= 0) return -1;
        buf += count;
        n -= count;
    }
    return 0;
}

int main(int argc, char **argv) {
    struct ifreq req = {.ifr_name = "lab0", .ifr_flags = IFF_TAP | IFF_NO_PI};
    int tap = open("/dev/net/tun", O_RDWR);
    int link = open("/dev/virtio-ports/lab", O_RDWR);
    if (link < 0 && argc == 2) link = open(argv[1], O_RDWR);
    if (link < 0 || ioctl(tap, TUNSETIFF, &req) < 0) {
        perror("guest Ethernet setup");
        return 1;
    }
    // Frames from an already booted peer can arrive before the guest shell
    // returns. Bring the guest TAP up before accepting the first frame.
    int ctl = socket(AF_INET, SOCK_DGRAM, 0);
    req.ifr_flags = IFF_UP;
    if (ctl < 0 || ioctl(ctl, SIOCSIFFLAGS, &req) < 0) {
        perror("guest Ethernet link up");
        return 1;
    }
    close(ctl);
    struct pollfd fds[] = {{tap, POLLIN, 0}, {link, POLLIN, 0}};
    char buf[2048];
    while (poll(fds, 2, -1) > 0) {
        if (fds[0].revents) {
            int n = read(tap, buf + 2, sizeof(buf) - 2);
            if (n <= 0) return 2;
            buf[0] = n >> 8;
            buf[1] = n & 255;
            if (transfer(link, buf, n + 2, 1)) return 3;
        }
        if (fds[1].revents) {
            if (transfer(link, buf, 2, 0)) return 4;
            int n = (unsigned char)buf[0] * 256 + (unsigned char)buf[1];
            if (n < 14 || n > 2046 || transfer(link, buf, n, 0)) return 5;
            if (write(tap, buf, n) != n) return 6;
        }
    }
    return 7;
}
