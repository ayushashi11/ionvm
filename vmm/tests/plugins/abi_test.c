/* A plugin for the tests of the C plugin ABI (vmm/tests/plugin_tests.rs). */
#include <stdlib.h>
#include <string.h>
#include "../../../include/ion_c_abi.h"

ION_PLUGIN_ABI_EXPORT;

static const IonHost* host;
static uint32_t counter_kind;
static int64_t closed_counters;

typedef struct Counter { int64_t n; } Counter;

static void close_counter(void* resource) {
    free(resource);
    closed_counters++;
}

static int32_t add(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)call; (void)argc;
    out->kind = ION_INT;
    out->as.i = args[0].as.i + args[1].as.i;
    return 0;
}

static int32_t shout(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    IonText text = args[0].as.text;
    char* buffer = malloc(text.len + 1);
    for (size_t i = 0; i < text.len; i++) {
        char c = text.ptr[i];
        buffer[i] = (c >= 'a' && c <= 'z') ? (char)(c - 32) : c;
    }
    buffer[text.len] = '!';
    int32_t status = host->text(call, buffer, text.len + 1, out);
    free(buffer);
    return status;
}

static int32_t sum(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)call; (void)argc;
    int64_t total = 0;
    for (size_t i = 0; i < args[0].as.ints.len; i++) total += args[0].as.ints.ptr[i];
    out->kind = ION_INT;
    out->as.i = total;
    return 0;
}

static int32_t squares(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    int64_t n = args[0].as.i;
    if (n < 0) {
        host->fail(call, "squares needs a count of at least 0");
        return 1;
    }
    int64_t* items = malloc(sizeof(int64_t) * (size_t)(n ? n : 1));
    for (int64_t i = 0; i < n; i++) items[i] = i * i;
    int32_t status = host->ints(call, items, (size_t)n, out);
    free(items);
    return status;
}

static int32_t counter_open(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    Counter* counter = malloc(sizeof(Counter));
    counter->n = args[0].as.i;
    return host->handle(call, counter_kind, counter, out);
}

static int32_t counter_next(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    void* resource;
    if (host->resource(call, counter_kind, &args[0], &resource) != 0) return 1;
    Counter* counter = resource;
    out->kind = ION_INT;
    out->as.i = counter->n++;
    return 0;
}

static int32_t counter_close(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc; (void)out;
    return host->close(call, &args[0]);
}

static int32_t closed(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)call; (void)args; (void)argc;
    out->kind = ION_INT;
    out->as.i = closed_counters;
    return 0;
}

/* Reads point.x and point.y and moves the point by dx. */
static int32_t move_x(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    IonValue x;
    if (host->field(call, &args[0], "x", &x) != 0) return 1;
    IonValue moved = { ION_INT, 0, { .i = x.as.i + args[1].as.i } };
    if (host->set_field(call, &args[0], "x", &moved) != 0) return 1;
    out->kind = ION_INT;
    out->as.i = moved.as.i;
    return 0;
}

/* Writes a text into an int field, which the VM must refuse. */
static int32_t break_x(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc; (void)out;
    IonValue text;
    host->text(call, "no", 2, &text);
    return host->set_field(call, &args[0], "x", &text);
}

static int32_t pair(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    const char* fields[2] = { "left", "right" };
    IonValue values[2] = { args[0], args[1] };
    return host->record(call, "Pair", fields, values, 2, out);
}

static int32_t describe(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    const IonValue* value = &args[0];
    int64_t n = -1;
    if (value->kind == ION_LIST) n = 1000 + (int64_t)value->as.list.len;
    if (value->kind == ION_RECORD) n = 2000 + (int64_t)value->as.record.len;
    if (value->kind == ION_TEXT) n = 3000 + (int64_t)value->as.text.len;
    IonValue items[2] = { { ION_INT, 0, { .i = (int64_t)value->kind } }, { ION_INT, 0, { .i = n } } };
    return host->list(call, items, 2, out);
}

/* Calls the program's function "twice" with the argument. */
static int32_t through_vm(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    return host->call_function(call, "twice", args, 1, out);
}

/* Calls a function value with 10. */
static int32_t apply(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)argc;
    IonValue ten = { ION_INT, 0, { .i = 10 } };
    return host->call_value(call, &args[0], &ten, 1, out);
}

/* Gives back a pointer the host never made, which the VM must refuse. */
static int32_t forged(IonCall* call, const IonValue* args, size_t argc, IonValue* out) {
    (void)call; (void)args; (void)argc;
    static const char text[] = "mine";
    out->kind = ION_TEXT;
    out->as.text.ptr = text;
    out->as.text.len = 4;
    return 0;
}

int32_t ionvm_plugin_init(const IonHost* given, IonRegistry* registry) {
    host = given;
    if (host->abi_version != ION_ABI_VERSION || host->size < sizeof(IonHost)) return 1;
    if (host->kind(registry, "test.counter", close_counter, &counter_kind) != 0) return 1;
    static const uint32_t two_ints[2] = { ION_INT, ION_INT };
    static const uint32_t one_int[1] = { ION_INT };
    static const uint32_t one_text[1] = { ION_TEXT };
    static const uint32_t one_ints[1] = { ION_INTS };
    static const uint32_t one_handle[1] = { ION_HANDLE };
    static const uint32_t object_int[2] = { ION_OBJECT, ION_INT };
    static const uint32_t one_object[1] = { ION_OBJECT };
    static const uint32_t two_any[2] = { ION_ANY, ION_ANY };
    static const uint32_t one_any[1] = { ION_ANY };
    static const uint32_t one_function[1] = { ION_FUNCTION };
    int32_t failed = 0;
    failed |= host->define(registry, "test.add", add, two_ints, 2, ION_INT, 0);
    failed |= host->define(registry, "test.shout", shout, one_text, 1, ION_TEXT, 0);
    failed |= host->define(registry, "test.sum", sum, one_ints, 1, ION_INT, 0);
    failed |= host->define(registry, "test.squares", squares, one_int, 1, ION_INTS, 0);
    failed |= host->define(registry, "test.counter_open", counter_open, one_int, 1, ION_HANDLE, 0);
    failed |= host->define(registry, "test.counter_next", counter_next, one_handle, 1, ION_INT, ION_SERIAL);
    failed |= host->define(registry, "test.counter_close", counter_close, one_handle, 1, ION_NIL, 0);
    failed |= host->define(registry, "test.closed", closed, NULL, 0, ION_INT, 0);
    failed |= host->define(registry, "test.move_x", move_x, object_int, 2, ION_INT, 0);
    failed |= host->define(registry, "test.break_x", break_x, one_object, 1, ION_NIL, 0);
    failed |= host->define(registry, "test.pair", pair, two_any, 2, ION_RECORD, 0);
    failed |= host->define(registry, "test.describe", describe, one_any, 1, ION_LIST, 0);
    failed |= host->define(registry, "test.through_vm", through_vm, one_any, 1, ION_ANY, 0);
    failed |= host->define(registry, "test.apply", apply, one_function, 1, ION_ANY, 0);
    failed |= host->define(registry, "test.forged", forged, NULL, 0, ION_TEXT, 0);
    return failed;
}
