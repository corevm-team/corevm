// Disposable guest only. A raw PTY pair at each end substitutes for the
// two virtio-serial ports. Keep the slave handles open until both peers attach.
#include <poll.h>
#include <pty.h>
#include <stdio.h>
#include <termios.h>
#include <unistd.h>

int main(void) {
    struct pollfd ends[2];
    int slave[2];
    char names[2][128];
    struct termios mode;
    for (int i = 0; i < 2; ++i) {
        ends[i].events = POLLIN;
        if (openpty(&ends[i].fd, &slave[i], names[i], NULL, NULL) ||
            tcgetattr(slave[i], &mode)) return 1;
        cfmakeraw(&mode);
        if (tcsetattr(slave[i], TCSANOW, &mode)) return 2;
    }
    printf("%s %s\n", names[0], names[1]);
    fflush(stdout);
    while (poll(ends, 2, -1) > 0) {
        for (int i = 0; i < 2; ++i) {
            if (!ends[i].revents) continue;
            // Small chunks exercise partial reads in link.c.
            char data[97];
            ssize_t n = read(ends[i].fd, data, sizeof data);
            if (n <= 0) return 3;
            for (ssize_t pos = 0; pos < n;) {
                ssize_t count = write(ends[1-i].fd, data + pos, n - pos);
                if (count <= 0) return 4;
                pos += count;
            }
        }
    }
    return 5;
}
