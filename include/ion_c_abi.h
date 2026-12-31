#ifndef ION_C_ABI_H
#define ION_C_ABI_H

/*
 * IonVM plugin ABI, version 2.
 *
 * A plugin is a shared library that IonVM loads with dlopen. It exports two symbols:
 *
 *     const uint32_t IONVM_PLUGIN_ABI = ION_ABI_VERSION;
 *     int32_t ionvm_plugin_init(const IonHost* host, IonRegistry* registry);
 *
 * `ION_PLUGIN_ABI_EXPORT;` defines the first one correctly in C and in C++ (where a plain `const`
 * would not be exported). `ionvm_plugin_init` defines the plugin's functions with `host->define`,
 * and returns 0. Any other
 * value, or a library without these symbols or with another ABI version, is refused.
 *
 * This ABI is for C, C++, Fortran, Pascal and anything else that can export a C function. Rust
 * plugins use the VM's own Rust types instead (vm_ffi), and must be built with the same rustc and
 * vmm version as the VM, which the loader checks.
 *
 * The rules, which keep a plugin from breaking the VM's own guarantees:
 *
 *  1. A plugin never holds VM memory. Arguments are valid only until the function returns. Arrays,
 *     texts, lists and records arrive as read-only views, and a result is copied into the VM with
 *     the host's `text`, `ints`, `floats`, `list` or `record` before the function returns.
 *  2. The VM never holds plugin memory either. A plugin resource that outlives a call (a file, a
 *     socket, a window) goes to the program as a handle made with `host->handle`. The VM owns the
 *     handle and calls the kind's close function exactly once: when the program closes it, when
 *     it is collected, or when its process ends. A handle can't be made up, used after it was
 *     closed, or used by a process that doesn't own it; sending it in a message moves it. These
 *     rules are proved in the model (model/IonHandles.lean).
 *  2b. A VM object (struct, array, map) can go to a plugin in two ways. As ION_LIST or ION_RECORD
 *     it is a read-only copy for the call. As ION_OBJECT it is a handle to the object itself,
 *     valid for the call, read through `host->field` and `host->item`, and written through
 *     `host->set_field` and `host->set_item` only if the calling process owns the object. The VM
 *     checks every such access against the real object.
 *  3. The VM checks every argument against the types given to `define` before the call, and the
 *     result against the result type after it. A wrong value ends the calling process with an
 *     error; it never reaches the plugin.
 *  4. A function runs on the stack of the worker thread that runs the calling process, and may run
 *     on several workers at the same time. Unless it was defined with ION_SERIAL, it must be safe to
 *     call from several threads at once.
 *  5. A function that fails calls `host->fail` with a message and returns non-zero. The calling
 *     process ends with that message; other processes go on.
 */

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define ION_ABI_VERSION 2

/* The kinds of values that cross the ABI. They are also the types given to `define`. */
#define ION_NIL     0u /* no payload */
#define ION_INT     1u /* `as.i`, 64 bits, wraps on overflow like Mesh ints */
#define ION_FLOAT   2u /* `as.f`, an IEEE double */
#define ION_BOOL    3u /* `as.b`, 0 or 1 */
#define ION_TEXT    4u /* `as.text`: UTF-8 */
#define ION_INTS    5u /* `as.ints`: an array of ints, `[Int]` in Mesh */
#define ION_FLOATS  6u /* `as.floats`: an array of floats, `[Float]` in Mesh */
#define ION_LIST    7u /* `as.list`: a copy of an array, tuple or other list of values */
#define ION_RECORD  8u /* `as.record`: a copy of a struct or enum value */
#define ION_OBJECT  9u /* `as.handle`: a VM object, by handle, valid for this call */
#define ION_FUNCTION 10u /* `as.handle`: a function or closure, called with `host->call_value` */
#define ION_HANDLE  11u /* `as.handle`: a plugin resource made with `host->handle` */
/* Only as a parameter or result type: the function takes or gives any of the kinds above. */
#define ION_ANY     255u

/* Flags for `define`. */
#define ION_SERIAL  1u /* never run this function on two workers at once */

/*
 * A text. `ptr` points to `len` bytes of valid UTF-8. A text that the VM passes also has a 0 byte
 * after its last one, so it can be used as a C string, unless the text itself holds a 0 byte.
 */
typedef struct IonText {
    const char* ptr;
    size_t len;
} IonText;

typedef struct IonInts {
    const int64_t* ptr;
    size_t len;
} IonInts;

typedef struct IonFloats {
    const double* ptr;
    size_t len;
} IonFloats;

typedef struct IonValue IonValue;

typedef struct IonList {
    const IonValue* items;
    size_t len;
} IonList;

/* A struct (`name` is its type) or an enum value (`name` is the variant, like "ok"). */
typedef struct IonRecord {
    IonText name;
    const IonText* fields; /* field names; empty names for a tuple-like variant */
    const IonValue* values;
    size_t len;
} IonRecord;

/* A handle: only the VM makes one, and it checks it on every use. */
typedef struct IonHandle {
    uint64_t slot;
    uint64_t gen;
} IonHandle;

/* A value. 48 bytes on 64-bit systems: the kind, 4 bytes of padding that must be 0, and the payload. */
struct IonValue {
    uint32_t kind;
    uint32_t _reserved;
    union {
        int64_t i;
        double f;
        int32_t b;
        IonText text;
        IonInts ints;
        IonFloats floats;
        IonList list;
        IonRecord record;
        IonHandle handle;
    } as;
};

/* One call of a plugin function. Valid until the function returns. */
typedef struct IonCall IonCall;

/* Where `ionvm_plugin_init` defines its functions. Valid until it returns. */
typedef struct IonRegistry IonRegistry;

/*
 * A plugin function. `args` holds `argc` values whose kinds the VM has already checked. The
 * function writes its result to `out`, which starts as nil, and returns 0. A text or array result
 * must be made with the host's `text`, `ints` or `floats`.
 */
typedef int32_t (*IonFunction)(IonCall* call, const IonValue* args, size_t argc, IonValue* out);

/* The close function of a kind of plugin resource. It runs exactly once for each handle. */
typedef void (*IonClose)(void* resource);

/* What the VM offers a plugin. Fields are only ever added at the end; `size` says how many there are. */
typedef struct IonHost {
    uint32_t abi_version; /* ION_ABI_VERSION */
    uint32_t size;        /* sizeof(IonHost) as the VM knows it */

    /*
     * Define a function. `name` is how programs call it, like "gui.show_message". `params` lists the
     * kind of each of its `param_count` parameters, and `result` the kind of its result. Returns 0,
     * or non-zero if the name is taken or a kind is unknown.
     */
    int32_t (*define)(IonRegistry* registry, const char* name, IonFunction function,
                      const uint32_t* params, size_t param_count, uint32_t result, uint32_t flags);

    /* Copy a result into the VM and point `out` at the copy. Return 0, or non-zero if the bytes of a
     * text aren't valid UTF-8 or memory runs out. */
    int32_t (*text)(IonCall* call, const char* ptr, size_t len, IonValue* out);
    int32_t (*ints)(IonCall* call, const int64_t* ptr, size_t len, IonValue* out);
    int32_t (*floats)(IonCall* call, const double* ptr, size_t len, IonValue* out);
    /* Build a list or a record result. The VM copies `items`/`values`, which may hold any kinds. */
    int32_t (*list)(IonCall* call, const IonValue* items, size_t len, IonValue* out);
    int32_t (*record)(IonCall* call, const char* name, const char* const* fields,
                      const IonValue* values, size_t len, IonValue* out);

    /*
     * Plugin resources. `kind` defines a kind once, during init, and gives back its number. `handle`
     * makes a handle owned by the calling process. `resource` gives the resource behind an argument
     * back, only if it is an open handle of that kind owned by the calling process; otherwise it
     * returns non-zero and the call must fail. `close` closes it now and runs the close function.
     */
    int32_t (*kind)(IonRegistry* registry, const char* name, IonClose close, uint32_t* kind);
    int32_t (*handle)(IonCall* call, uint32_t kind, void* resource, IonValue* out);
    int32_t (*resource)(IonCall* call, uint32_t kind, const IonValue* value, void** resource);
    int32_t (*close)(IonCall* call, const IonValue* value);

    /*
     * VM objects passed as ION_OBJECT. Reads give a copy that stays valid until the function
     * returns. Writes fail unless the calling process owns the object, and the VM checks the new
     * value against the field's type. Each returns 0, or non-zero (no such field, index out of
     * range, wrong type, not owned).
     */
    int32_t (*field)(IonCall* call, const IonValue* object, const char* name, IonValue* out);
    int32_t (*set_field)(IonCall* call, const IonValue* object, const char* name, const IonValue* value);
    int32_t (*length)(IonCall* call, const IonValue* object, size_t* len);
    int32_t (*item)(IonCall* call, const IonValue* object, size_t index, IonValue* out);
    int32_t (*set_item)(IonCall* call, const IonValue* object, size_t index, const IonValue* value);

    /* Say why the call failed. The VM copies the message. Returns 0. */
    int32_t (*fail)(IonCall* call, const char* message);

    /*
     * Call a function of the program, or a built-in one, and wait for its result, which stays valid
     * until this plugin function returns. It runs in the calling process. It must not wait for a
     * message: if it tries, the call fails. Returns 0, or non-zero if the function doesn't exist,
     * fails, or the arguments don't fit it.
     */
    int32_t (*call_function)(IonCall* call, const char* name, const IonValue* args, size_t argc, IonValue* out);
    /* The same for an ION_FUNCTION argument. */
    int32_t (*call_value)(IonCall* call, const IonValue* function, const IonValue* args, size_t argc, IonValue* out);
} IonHost;

/* What a plugin exports. */
typedef int32_t (*IonPluginInit)(const IonHost* host, IonRegistry* registry);

#ifdef __cplusplus
#define ION_PLUGIN_ABI_EXPORT extern "C" __attribute__((visibility("default"))) const uint32_t IONVM_PLUGIN_ABI = ION_ABI_VERSION
#else
#define ION_PLUGIN_ABI_EXPORT __attribute__((visibility("default"))) const uint32_t IONVM_PLUGIN_ABI = ION_ABI_VERSION
#endif

#ifdef __cplusplus
}
#endif

#endif /* ION_C_ABI_H */
