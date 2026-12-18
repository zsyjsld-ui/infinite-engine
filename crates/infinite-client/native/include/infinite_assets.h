#ifndef INFINITE_NATIVE_ASSETS_H
#define INFINITE_NATIVE_ASSETS_H
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif
enum {
    IE_FOREGROUND = 1, IE_CONNECTED = 2, IE_METERED = 4,
    IE_IN_COMBAT = 8, IE_INPUT_STALLED = 16
};

// UTF-8 arguments use byte counts excluding the terminator.
// Open, reads and close belong on worker threads. Zero means open failed.
uint64_t ie_assets_open(const char *json, size_t length);
void ie_assets_consent(uint64_t id, uint32_t receive, uint32_t share);
void ie_assets_sample(uint64_t id, uint32_t flags, uint32_t rtt_ms,
                      uint32_t jitter_ms, uint32_t frame_ms, uint32_t queued_bytes);
void ie_assets_map_loaded(uint64_t id, uint32_t milliseconds);

// Read and status return bytes written, or -1 on error. Pass NULL to query
// full file size or JSON length. The JSON is not NUL-terminated.
// Path and output buffers must be valid, non-overlapping for the entire call.
int64_t ie_assets_read(uint64_t id, const char *path, size_t length,
                       void *out, size_t capacity);
int64_t ie_assets_read_range(uint64_t id, const char *path, size_t length,
                             size_t offset, void *out, size_t count);
int64_t ie_assets_status(uint64_t id, void *out, size_t capacity);
// On success calls receive exactly once. Copy the UTF-8 JSON before returning.
// Neither the callback nor its context is retained. Returns 1 on success.
int32_t ie_assets_incidents(uint64_t id, void (*receive)(const uint8_t*, size_t, void*), void *context);
void ie_assets_close(uint64_t id);
#ifdef __cplusplus
}
#endif
#endif
