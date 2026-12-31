// A GTK 3 plugin for IonVM (plugin ABI 2, see include/ion_c_abi.h).
//
//   g++ -shared -fPIC -O2 libgui.cpp $(pkg-config --cflags --libs gtk+-3.0) -o libgui.so
//
// Without GTK, build with -DIONVM_NO_GTK: dialogs are then printed instead.
#ifndef IONVM_NO_GTK
#include <gtk/gtk.h>
#endif
#include <cstdio>
#include <cstdlib>
#include <string>
#include "../../include/ion_c_abi.h"

ION_PLUGIN_ABI_EXPORT;

extern "C" {

static const IonHost* host;

static std::string text_of(const IonValue& value) {
    return std::string(value.as.text.ptr, value.as.text.len);
}

#ifndef IONVM_NO_GTK
static gboolean close_dialog(gpointer dialog) {
    gtk_dialog_response(GTK_DIALOG(dialog), GTK_RESPONSE_OK);
    return FALSE;
}
#endif

// gui.show_message(message: text, title: text) -> int. The dialog closes by itself after
// IONVM_GTK_TIMEOUT_MS milliseconds (150 by default), so that tests need no click.
static int32_t show_message(IonCall* call, const IonValue* args, size_t, IonValue* out) {
    (void)call;
    std::string message = text_of(args[0]);
    std::string title = text_of(args[1]);
    int response = 1;
#ifndef IONVM_NO_GTK
    // GTK may only be used from one thread; the function is defined ION_SERIAL.
    if (gtk_init_check(nullptr, nullptr)) {
        GtkWidget* dialog = gtk_message_dialog_new(nullptr, GTK_DIALOG_MODAL, GTK_MESSAGE_INFO, GTK_BUTTONS_OK,
                                                   "%s", message.c_str());
        gtk_window_set_title(GTK_WINDOW(dialog), title.c_str());
        const char* timeout = getenv("IONVM_GTK_TIMEOUT_MS");
        g_timeout_add(timeout ? (guint)atoi(timeout) : 150, close_dialog, dialog);
        response = gtk_dialog_run(GTK_DIALOG(dialog));
        gtk_widget_destroy(dialog);
        while (gtk_events_pending()) gtk_main_iteration();
    } else
#endif
    {
        printf("[libgui headless] %s: %s\n", title.c_str(), message.c_str());
    }
    out->kind = ION_INT;
    out->as.i = response;
    return 0;
}

// gui.yield_calc(base: int) -> int: asks the VM for sqrt(100.0) and adds it to base.
static int32_t yield_calc(IonCall* call, const IonValue* args, size_t, IonValue* out) {
    IonValue hundred{};
    hundred.kind = ION_FLOAT;
    hundred.as.f = 100.0;
    IonValue root{};
    if (host->call_function(call, "sqrt", &hundred, 1, &root) != 0) return 1;
    if (root.kind != ION_FLOAT) {
        host->fail(call, "sqrt gave something other than a float");
        return 1;
    }
    out->kind = ION_INT;
    out->as.i = args[0].as.i + (int64_t)root.as.f;
    return 0;
}

int32_t ionvm_plugin_init(const IonHost* given, IonRegistry* registry) {
    host = given;
    if (host->abi_version != ION_ABI_VERSION || host->size < sizeof(IonHost)) return 1;
    static const uint32_t two_texts[] = {ION_TEXT, ION_TEXT};
    static const uint32_t one_int[] = {ION_INT};
    if (host->define(registry, "gui.show_message", show_message, two_texts, 2, ION_INT, ION_SERIAL) != 0) return 1;
    return host->define(registry, "gui.yield_calc", yield_calc, one_int, 1, ION_INT, 0);
}

}
