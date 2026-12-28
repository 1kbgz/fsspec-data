#ifndef FSSPEC_DATA_H
#define FSSPEC_DATA_H

#include <stddef.h>
#include <stdint.h>
#include <arrow/c/abi.h>

#ifdef __cplusplus
extern "C" {
#endif

#define FSSPEC_DATA_ABI_VERSION 1
#define FSSPEC_DATA_CAPSULE_NAME "fsspec_data.registry.v1"

struct fsspec_data_handle;
struct fsspec_data_response;

struct fsspec_data_buffer {
    const uint8_t *data;
    size_t len;
    void *private_data;
    void (*release)(void *private_data);
};

/* Callbacks may be concurrent. Calls borrow args and child for their duration.
 * Non-NULL Arrow inputs transfer ownership, including on failure: the callback
 * must replace them with released structs. out must point to empty storage.
 * All pointers, callbacks and the producing library must remain valid until
 * their last owned object is released. No callback may unwind across this ABI.
 */
struct fsspec_data_handle {
    uint32_t abi_version;
    size_t struct_size;
    void *data;
    void (*invoke)(void *data, uint32_t operation, const uint8_t *args, size_t args_len,
                   const struct fsspec_data_handle *child,
                   struct ArrowSchema *schema, struct ArrowArray *array,
                   struct fsspec_data_response *out);
    void *(*retain)(void *data);
    void (*release)(void *data);
};

/* The v1 registry is borrowed until library unload. Do not release it.
 * Check the ABI version before use. A NULL registry indicates initialization failure. */
uint32_t fsspec_data_abi_version(void);
const struct fsspec_data_handle *fsspec_data_registry_v1(void);

struct fsspec_data_response {
    int32_t error_kind; /* 0: success; otherwise fsspec-rs ErrorKind. */
    uint8_t retry_safe;
    struct fsspec_data_buffer payload; /* JSON, raw bytes, or UTF-8 error message. */
    struct fsspec_data_handle handle;
    struct ArrowSchema schema;
    struct ArrowArrayStream stream;
};

/* Owned responses and their release callbacks must support transfer to another thread. */
enum fsspec_data_operation {
    /* Optional host discovery callback. DISCOVER and IS_REGISTERED take
     * [kind, name, secondary_key]. IS_REGISTERED excludes built-ins. */
    FSSPEC_DATA_SET_DISCOVERY = 120,
    FSSPEC_DATA_DISCOVER = 121,
    FSSPEC_DATA_IS_REGISTERED = 122,
    /* Query [kind, protocol] without discovery. Returns an optional factory handle. */
    FSSPEC_DATA_GET_FACTORY = 123,
    /* Query [kind, protocol] after SOURCES with {"capabilities":true} advertises
     * "storage_options_schema":1. Returns a JSON Schema string or null. */
    FSSPEC_DATA_STORAGE_OPTIONS_SCHEMA = 124,
    /* Optional "watch":1 source capability. Cancel must not acquire the next-call lock. */
    FSSPEC_DATA_WATCH = 29,
    FSSPEC_DATA_WATCH_NEXT = 110,
    FSSPEC_DATA_WATCH_CANCEL = 111,
    FSSPEC_DATA_WATCH_CLOSE = 112,
    /* Optional "async_watch":1. Uses ASYNC_NEXT/CLOSE and existing operation handles. */
    FSSPEC_DATA_WATCH_ASYNC = 113,
    /* Advertised by source factories as "async_scan":1; existing layouts are unchanged. */
    FSSPEC_DATA_SCAN_ASYNC = 100,
    FSSPEC_DATA_ASYNC_NEXT = 101,
    FSSPEC_DATA_ASYNC_CLOSE = 102,
    FSSPEC_DATA_ASYNC_STATE = 103,
    FSSPEC_DATA_ASYNC_TAKE = 104,
    FSSPEC_DATA_ASYNC_CANCEL = 105,
    FSSPEC_DATA_ASYNC_SUBSCRIBE = 106,
    FSSPEC_DATA_ASYNC_DRAIN = 107,
    FSSPEC_DATA_ASYNC_READY = 108,
    /* Registrations may include "storage_options_schema":{"version":1,"schema":"..."}.
     * Older registries ignore this field. The schema describes connection options. */
    FSSPEC_DATA_REGISTER_SOURCE = 1,
    FSSPEC_DATA_REGISTER_SINK = 2,
    FSSPEC_DATA_OPEN_SOURCE = 3,
    FSSPEC_DATA_OPEN_SINK = 4,
    FSSPEC_DATA_SOURCES = 5,
    FSSPEC_DATA_SINKS = 6,
    FSSPEC_DATA_REGISTER_CODEC = 7,
    FSSPEC_DATA_GET_CODEC = 8,
    FSSPEC_DATA_CODECS = 9,
    FSSPEC_DATA_CREATE = 10,
    FSSPEC_DATA_CODEC_FROM_PATH = 11,
    FSSPEC_DATA_DESCRIBE = 20,
    FSSPEC_DATA_CHILDREN = 21,
    FSSPEC_DATA_METADATA = 22,
    FSSPEC_DATA_SCHEMA = 23,
    FSSPEC_DATA_SCAN = 24,
    FSSPEC_DATA_OPEN_RAW = 25,
    /* Requires scan_request.version == 1 in the source factory response. */
    FSSPEC_DATA_SCAN_REQUEST = 26,
    /* Requires array == 1 in the source factory response. */
    FSSPEC_DATA_ARRAY_INFO = 27,
    FSSPEC_DATA_READ_ARRAY = 28,
    FSSPEC_DATA_READ_ARRAY_ASYNC = 114,
    FSSPEC_DATA_OPEN_WRITER = 30,
    FSSPEC_DATA_WRITER_STATE = 40,
    FSSPEC_DATA_WRITE_BATCH = 41,
    FSSPEC_DATA_FLUSH = 42,
    FSSPEC_DATA_COMMIT = 43,
    FSSPEC_DATA_FINISH = 44,
    FSSPEC_DATA_ABORT = 45,
    FSSPEC_DATA_CLOSE = 46,
    FSSPEC_DATA_RESOLVE = 47,
    FSSPEC_DATA_READ = 50,
    FSSPEC_DATA_SEEK = 51,
    FSSPEC_DATA_CONFIGURE_CODEC = 65,
    FSSPEC_DATA_CODEC_INFO = 60,
    FSSPEC_DATA_DECODE = 61,
    FSSPEC_DATA_INFER_SCHEMA = 62,
    FSSPEC_DATA_START_CODEC_WRITER = 63,
    FSSPEC_DATA_WRITE = 64,
    FSSPEC_DATA_REGISTER_SCHEMA_FORMAT = 70,
    FSSPEC_DATA_GET_SCHEMA_FORMAT = 71,
    FSSPEC_DATA_SCHEMA_FORMATS = 72,
    FSSPEC_DATA_REGISTER_SCHEMA_PROVIDER = 73,
    FSSPEC_DATA_GET_SCHEMA_PROVIDER = 74,
    FSSPEC_DATA_SCHEMA_PROVIDERS = 75,
    FSSPEC_DATA_REGISTER_CONVERTER = 76,
    FSSPEC_DATA_GET_CONVERTER = 77,
    FSSPEC_DATA_CONVERTERS = 78,
    FSSPEC_DATA_DECODE_SCHEMA = 80,
    FSSPEC_DATA_FETCH_SCHEMA = 81,
    FSSPEC_DATA_CONVERT = 82,
    FSSPEC_DATA_REGISTER_VIEW_RENDERER = 90,
    FSSPEC_DATA_GET_VIEW_RENDERER = 91,
    FSSPEC_DATA_VIEW_RENDERERS = 92,
    FSSPEC_DATA_RENDER_VIEW = 93
};

/* Only call for an owned response. Moving a field out requires zeroing that field. */
static inline void fsspec_data_response_release(struct fsspec_data_response *response) {
    if (response->payload.release) {
        response->payload.release(response->payload.private_data);
        response->payload.release = NULL;
    }
    if (response->handle.data && response->handle.release) {
        response->handle.release(response->handle.data);
        response->handle.data = NULL;
    }
    if (response->schema.release) response->schema.release(&response->schema);
    if (response->stream.release) response->stream.release(&response->stream);
}

#ifdef __cplusplus
}
#endif
#endif
