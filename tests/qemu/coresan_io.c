// Guest-side only. CoreSAN UDS v1. The source stays open until verify succeeds.
#include <endian.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static int channel;
static uint64_t file_id;

static void transfer(void *data, size_t remaining, int send_data) {
    char *ptr = data;
    while (remaining) {
        ssize_t n = send_data ? write(channel, ptr, remaining) : read(channel, ptr, remaining);
        if (n <= 0) exit(20);
        ptr += n;
        remaining -= n;
    }
}

static void request(uint32_t cmd, uint64_t offset, void *data, uint32_t size,
                    void *reply, uint32_t length) {
    struct header {
        uint32_t magic, command;
        uint64_t file, offset;
        uint32_t size, flags;
    } h = {htole32(0x53414e31), htole32(cmd), htole64(file_id), htole64(offset), htole32(size), 0};
    _Static_assert(sizeof(h) == 32, "CoreSAN header");
    transfer(&h, sizeof(h), 1);
    if (data) transfer(data, size, 1);
    uint32_t r[4];
    transfer(r, sizeof(r), 0);
    if (le32toh(r[0]) != 0x53414e52 || r[1] || le32toh(r[2]) != length || r[3]) exit(30 + cmd);
    if (length) transfer(reply, length, 0);
}

int main(int argc, char **argv) {
    if (argc != 3 || (strcmp(argv[1], "source") && strcmp(argv[1], "target"))) return 1;
    int source = !strcmp(argv[1], "source");
    char payload[48] = "across-boundary";
    if (source && (scanf("%32[0-9a-f]", payload+15) != 1 || strlen(payload) != 47)) return 2;
    alarm(100);
    struct sockaddr_un addr = {.sun_family=AF_UNIX};
    if (strlen(argv[2]) >= sizeof(addr.sun_path)) return 3;
    strcpy(addr.sun_path, argv[2]);
    channel = socket(AF_UNIX, SOCK_STREAM, 0);
    if (channel < 0 || connect(channel, (struct sockaddr *)&addr, sizeof(addr))) return 4;
    char path[] = "probe.raw";
    uint64_t number;
    request(0, 0, path, sizeof(path)-1, &number, 8);
    file_id = le64toh(number);
    if (source) {
        request(2, 4093, payload, 47, NULL, 0);
        request(3, 0, NULL, 0, NULL, 0);
    }
    request(5, 0, NULL, 0, &number, 8);
    if (le64toh(number) != 4140) return 5;
    unsigned char bytes[48], exact[47];
    request(1, 4093, NULL, 47, exact, 47);
    request(1, 4092, NULL, 48, bytes, 48);
    if (bytes[0] || memcmp(bytes+1, exact, 47)) return 6;
    if (source && memcmp(exact, payload, 47)) return 7;
    printf("IO %" PRIu64 " %ld ", file_id, (long)getpid());
    for (size_t i = 0; i < sizeof(exact); ++i) printf("%02x", exact[i]);
    puts("");
    fflush(stdout);
    if (source) {
        while (access("release", F_OK)) usleep(50000);
    }
    request(4, 0, NULL, 0, NULL, 0);
    close(channel);
    puts("CLOSED");
    return 0;
}
