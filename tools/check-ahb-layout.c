// check-ahb-layout.c — what layout does gralloc actually hand the scan-out pool?
//
// The direct route needs the guest's pixmap to arrive as a buffer the pool can
// own. The pool allocates through `AHardwareBuffer_allocate` with a fixed usage
// set (`gndrm-android/src/ffi.rs`, `SCANOUT_POOL_USAGE`), and the daemon
// advertises `IN_FORMATS` modifiers on the emulated primary plane so clients
// allocate something it can serve. Those two have to agree, and until this tool
// existed the agreement was asserted rather than measured.
//
// What it measures. `AHardwareBuffer_Desc` carries no modifier — only
// (width, height, format, layers, usage) — so the layout gralloc chose is only
// visible from the handle: `native_handle_t.data[0..numFds]` are the dma-bufs,
// and a compressed layout carries auxiliary bytes (metadata pages) that a linear
// one does not. For a 4-bytes-per-pixel format the discriminator is
//
//     fstat(fd0).st_size  vs  width * height * 4
//
// equal ⇒ linear. Longer ⇒ gralloc produced auxiliary memory, so the buffer is
// NOT the tight linear layout a length-only scan-out request would name.
//
// Two facts this tool exists to keep honest, both measured on Odin 3 (Adreno,
// API 35):
//
//   1. The layout is decided by the FORMAT, not by the device or the usage bits.
//      Format 5 (B8G8R8A8, the daemon's `bgra` session layout) comes back tight
//      under every usage tried; format 1 (R8G8B8A8, the `rgba` layout) comes
//      back with 61 440 bytes of metadata as soon as `COMPOSER_OVERLAY` is set.
//   2. Every handle here has TWO fds whether or not it is compressed, so
//      `numFds` must not be used as the test. Only the size comparison is.
//
// It is deliberately not part of the gamescope payload: it needs no session, no
// X connection and no app process, so it runs as the shell user from
// /data/local/tmp. See tools/build-ahb-layout.sh for the build and the push.
//
// Output: one line per case, then the advertisement the daemon should make for
// the session format it will actually allocate.

#define _GNU_SOURCE
#include <android/hardware_buffer.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/stat.h>

// `native_handle_t`'s prefix (<cutils/native_handle.h>); the NDK does not expose
// the type. `data` is a flexible array whose first `numFds` entries are the
// descriptors, fd 0 being the buffer itself. Same reading as
// `gndrm-android/src/ffi.rs`.
typedef struct {
    int version;
    int numFds;
    int numInts;
    int data[];
} nh_t;

typedef const nh_t *(*get_native_handle_fn)(const AHardwareBuffer *);

// `AHARDWAREBUFFER_FORMAT_B8G8R8A8_UNORM` is not in the NDK header (the public
// enum dropped it), but it is the HAL value `wire.rs` names for the bgra layout.
#define AHBA_FMT_BGRA_8888 5

// Mirror of `SCANOUT_POOL_USAGE` in `gndrm-android/src/ffi.rs`. If that set
// changes, this must follow or the measurement stops describing the pool.
#define POOL_USAGE                                                            \
    (AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN | AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE | \
     AHARDWAREBUFFER_USAGE_GPU_COLOR_OUTPUT | AHARDWAREBUFFER_USAGE_COMPOSER_OVERLAY)

static get_native_handle_fn p_get_native_handle;

/// One allocation with `usage`, reported as a line. Returns 1 when gralloc
/// produced a tight linear buffer, 0 when it produced auxiliary bytes, -1 when
/// the case could not be measured.
static int trial(const char *label, uint32_t w, uint32_t h, uint32_t fmt, uint64_t usage) {
    AHardwareBuffer_Desc d = {0};
    d.width = w;
    d.height = h;
    d.layers = 1;
    d.format = fmt;
    d.usage = usage;

    if (!AHardwareBuffer_isSupported(&d)) {
        printf("  %-26s fmt=%-2u usage=0x%-5llx  isSupported=0 (no measurement)\n", label, fmt,
               (unsigned long long)usage);
        return -1;
    }
    AHardwareBuffer *b = NULL;
    int rc = AHardwareBuffer_allocate(&d, &b);
    if (rc != 0 || b == NULL) {
        printf("  %-26s fmt=%-2u usage=0x%-5llx  allocate rc=%d\n", label, fmt,
               (unsigned long long)usage, rc);
        return -1;
    }
    AHardwareBuffer_Desc real = {0};
    AHardwareBuffer_describe(b, &real);

    printf("  %-26s fmt=%-2u usage=0x%-5llx  %ux%u stride=%-5u  ", label, fmt,
           (unsigned long long)usage, real.width, real.height, real.stride);

    int verdict = -1;
    const nh_t *nh = p_get_native_handle ? p_get_native_handle(b) : NULL;
    if (nh == NULL || nh->numFds < 1) {
        printf("no handle (getNativeHandle unavailable)\n");
    } else {
        uint64_t tight = (uint64_t)real.width * (uint64_t)real.height * 4u;
        uint64_t fd0 = 0;
        struct stat st;
        if (fstat(nh->data[0], &st) == 0) {
            fd0 = (uint64_t)st.st_size;
        }
        printf("nfds=%d fd0=%-9llu tight=%-9llu  ", nh->numFds, (unsigned long long)fd0,
               (unsigned long long)tight);
        if (fd0 == tight) {
            printf("LINEAR (tight)\n");
            verdict = 1;
        } else if (fd0 > tight) {
            printf("NOT LINEAR (+%llu aux bytes)\n", (unsigned long long)(fd0 - tight));
            verdict = 0;
        } else {
            printf("SHORT (%llu bytes missing) — check the format's bpp\n",
                   (unsigned long long)(tight - fd0));
        }
    }
    AHardwareBuffer_release(b);
    return verdict;
}

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;

    void *lib = dlopen("libnativewindow.so", RTLD_NOW | RTLD_LOCAL);
    printf("libnativewindow.so: %s\n", lib ? "opened" : dlerror());
    if (lib == NULL) {
        return 1;
    }
    // Present, but never in the NDK: the per-API stub libraries from 27 to 35
    // export neither this nor createFromHandle, so its presence can only be
    // discovered at runtime.
    p_get_native_handle = (get_native_handle_fn)dlsym(lib, "AHardwareBuffer_getNativeHandle");
    printf("  AHardwareBuffer_getNativeHandle      %s\n",
           p_get_native_handle ? "PRESENT" : "absent");
    printf("  AHardwareBuffer_createFromHandle     %s\n",
           dlsym(lib, "AHardwareBuffer_createFromHandle") ? "PRESENT" : "absent");
    printf("  AHardwareBuffer_recvHandleFromUnixSocket %s\n",
           dlsym(lib, "AHardwareBuffer_recvHandleFromUnixSocket") ? "PRESENT" : "absent");
    if (p_get_native_handle == NULL) {
        printf("\nNo getNativeHandle: layout cannot be read, only assumed.\n");
        return 1;
    }

    // The two geometries the product actually runs: the nested (-w/-h) size and
    // the output (-W/-H) size.
    const struct {
        uint32_t w, h;
    } sizes[] = {{1920, 1080}, {1280, 720}};

    for (unsigned i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++) {
        printf("\n== %ux%u, format 5 (B8G8R8A8 — the `bgra` session layout) ==\n", sizes[i].w,
               sizes[i].h);
        int bgra = trial("pool usage", sizes[i].w, sizes[i].h, AHBA_FMT_BGRA_8888, POOL_USAGE);

        printf("\n== %ux%u, format 1 (R8G8B8A8 — the `rgba` session layout) ==\n", sizes[i].w,
               sizes[i].h);
        int rgba = trial("pool usage", sizes[i].w, sizes[i].h, AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
                         POOL_USAGE);
        trial("no COMPOSER_OVERLAY", sizes[i].w, sizes[i].h,
              AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
              AHARDWAREBUFFER_USAGE_CPU_READ_OFTEN | AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE |
                  AHARDWAREBUFFER_USAGE_GPU_COLOR_OUTPUT);
        trial("GPU only", sizes[i].w, sizes[i].h, AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM,
              AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE | AHARDWAREBUFFER_USAGE_GPU_COLOR_OUTPUT);

        // HDR swaps the pool's format (see served_ahb_format); it is a 32-bit
        // word like the others, so the same size test applies.
        printf("\n== %ux%u, format 0x2b (R10G10B10A2 — the HDR pool format) ==\n", sizes[i].w,
               sizes[i].h);
        trial("pool usage", sizes[i].w, sizes[i].h, AHARDWAREBUFFER_FORMAT_R10G10B10A2_UNORM,
              POOL_USAGE);

        // The advertisement the daemon should make: advertise a linear-only
        // plane exactly when the allocation it will hand out is linear, because
        // a linear-only advertisement is what steers a client to allocate the
        // layout the pool can own.
        printf("\n  -> advertise for `bgra`: %s\n",
               bgra == 1 ? "[LINEAR] only (pool allocates tight linear)"
                         : "[LINEAR, QCOM_COMPRESSED] (pool allocates non-linear)");
        printf("  -> advertise for `rgba`: %s\n",
               rgba == 1 ? "[LINEAR] only (pool allocates tight linear)"
                         : "[LINEAR, QCOM_COMPRESSED] (pool allocates non-linear)");
    }

    printf("\nA `NOT LINEAR` verdict is proof the buffer is not the tight linear layout a\n"
           "length-only scan-out request would name. It is NOT proof of which modifier\n"
           "gralloc chose: AHardwareBuffer has no modifier accessor, so QCOM_COMPRESSED is\n"
           "an inference from the vendor (Adreno/UBWC), not a measurement.\n");
    return 0;
}
