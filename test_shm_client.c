/*
 * Minimal Wayland SHM client for testing wayland-flinger.
 * Draws a colored rectangle using wl_shm (ARGB8888), no EGL/GPU needed.
 *
 * Build: cc -o test_shm_client test_shm_client.c $(pkg-config --cflags --libs wayland-client)
 * Run:   WAYLAND_DISPLAY=wayland-flinger-0 ./test_shm_client
 */

#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>
#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"

static struct wl_display *display;
static struct wl_registry *registry;
static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct xdg_wm_base *xdg_wm_base;
static struct wl_surface *surface;
static struct xdg_surface *xdg_surface;
static struct xdg_toplevel *xdg_toplevel;
static int configured = 0;

#define WIDTH 400
#define HEIGHT 300

/* XDG shell handlers */
static void xdg_surface_configure(void *data, struct xdg_surface *surf, uint32_t serial) {
    xdg_surface_ack_configure(surf, serial);
    configured = 1;
}

static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void xdg_toplevel_configure(void *data, struct xdg_toplevel *tl,
    int32_t w, int32_t h, struct wl_array *states) {
    /* ignore resize for test */
}

static void xdg_toplevel_close(void *data, struct xdg_toplevel *tl) {
    exit(0);
}

static void xdg_toplevel_configure_bounds(void *data, struct xdg_toplevel *tl,
    int32_t w, int32_t h) {}

static void xdg_toplevel_wm_capabilities(void *data, struct xdg_toplevel *tl,
    struct wl_array *caps) {}

static const struct xdg_toplevel_listener xdg_toplevel_listener = {
    .configure = xdg_toplevel_configure,
    .close = xdg_toplevel_close,
    .configure_bounds = xdg_toplevel_configure_bounds,
    .wm_capabilities = xdg_toplevel_wm_capabilities,
};

static void xdg_wm_base_ping(void *data, struct xdg_wm_base *base, uint32_t serial) {
    xdg_wm_base_pong(base, serial);
}

static const struct xdg_wm_base_listener xdg_wm_base_listener = {
    .ping = xdg_wm_base_ping,
};

/* Create an SHM buffer with a gradient */
static struct wl_buffer *create_buffer(void) {
    int stride = WIDTH * 4;
    int size = stride * HEIGHT;

    /* Create anonymous shared memory file */
    int fd = memfd_create("shm-buffer", 0);
    if (fd < 0) { perror("memfd_create"); exit(1); }
    if (ftruncate(fd, size) < 0) { perror("ftruncate"); exit(1); }

    uint32_t *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) { perror("mmap"); exit(1); }

    /* Fill with a gradient: blue → green */
    for (int y = 0; y < HEIGHT; y++) {
        for (int x = 0; x < WIDTH; x++) {
            uint8_t r = 40;
            uint8_t g = (uint8_t)(x * 255 / WIDTH);
            uint8_t b = (uint8_t)(y * 255 / HEIGHT);
            data[y * WIDTH + x] = (0xFF << 24) | (r << 16) | (g << 8) | b;  /* ARGB */
        }
    }
    munmap(data, size);

    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, size);
    struct wl_buffer *buffer = wl_shm_pool_create_buffer(pool, 0,
        WIDTH, HEIGHT, stride, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);

    return buffer;
}

/* Registry handlers */
static void registry_global(void *data, struct wl_registry *reg,
    uint32_t name, const char *interface, uint32_t version) {
    if (strcmp(interface, "wl_compositor") == 0)
        compositor = wl_registry_bind(reg, name, &wl_compositor_interface, 4);
    else if (strcmp(interface, "wl_shm") == 0)
        shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    else if (strcmp(interface, "xdg_wm_base") == 0) {
        xdg_wm_base = wl_registry_bind(reg, name, &xdg_wm_base_interface, 2);
        xdg_wm_base_add_listener(xdg_wm_base, &xdg_wm_base_listener, NULL);
    }
}

static void registry_global_remove(void *data, struct wl_registry *reg, uint32_t name) {}

static const struct wl_registry_listener registry_listener = {
    .global = registry_global,
    .global_remove = registry_global_remove,
};

int main(void) {
    display = wl_display_connect(NULL);
    if (!display) {
        fprintf(stderr, "Failed to connect to Wayland display.\n"
                        "Set WAYLAND_DISPLAY=wayland-flinger-0\n");
        return 1;
    }

    registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, NULL);
    wl_display_roundtrip(display);

    if (!compositor || !shm || !xdg_wm_base) {
        fprintf(stderr, "Missing required globals (compositor=%p shm=%p xdg=%p)\n",
                (void*)compositor, (void*)shm, (void*)xdg_wm_base);
        return 1;
    }

    /* Create surface */
    surface = wl_compositor_create_surface(compositor);
    xdg_surface = xdg_wm_base_get_xdg_surface(xdg_wm_base, surface);
    xdg_surface_add_listener(xdg_surface, &xdg_surface_listener, NULL);
    xdg_toplevel = xdg_surface_get_toplevel(xdg_surface);
    xdg_toplevel_add_listener(xdg_toplevel, &xdg_toplevel_listener, NULL);
    xdg_toplevel_set_title(xdg_toplevel, "wayland-flinger test");
    wl_surface_commit(surface);

    /* Wait for configure */
    while (!configured)
        wl_display_dispatch(display);

    /* Attach SHM buffer and commit */
    struct wl_buffer *buffer = create_buffer();
    wl_surface_attach(surface, buffer, 0, 0);
    wl_surface_damage_buffer(surface, 0, 0, WIDTH, HEIGHT);
    wl_surface_commit(surface);
    wl_display_flush(display);

    printf("Buffer committed (%dx%d ARGB8888). Sending frames for 3 seconds...\n", WIDTH, HEIGHT);

    /* Keep the connection alive for a few seconds, re-committing periodically */
    for (int i = 0; i < 30; i++) {
        wl_display_dispatch_pending(display);
        wl_display_flush(display);
        usleep(100000); /* 100ms = ~10fps */

        /* Re-commit to trigger another capture */
        wl_surface_damage_buffer(surface, 0, 0, WIDTH, HEIGHT);
        wl_surface_commit(surface);
    }

    printf("Done. Cleaning up.\n");
    xdg_toplevel_destroy(xdg_toplevel);
    xdg_surface_destroy(xdg_surface);
    wl_surface_destroy(surface);
    wl_buffer_destroy(buffer);
    wl_display_disconnect(display);
    return 0;
}
