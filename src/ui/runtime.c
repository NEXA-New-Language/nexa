/* NEXA UI 1.0 native runtime (spec section 8).
 *
 * This is the runtime the generated x86-64 code links against. It is a
 * native runtime: it does not translate the UI to HTML, CSS or JavaScript
 * and it does not run in a browser.
 *
 * Two backends:
 *  - Windowed (GTK 3): used when a display is available (DISPLAY or
 *    WAYLAND_DISPLAY set) and the program was linked with GTK. The
 *    generated render function builds real native widgets; every event
 *    re-renders in place.
 *  - Headless: used otherwise, and forced with NEXA_UI_HEADLESS=1. The
 *    render function prints a deterministic snapshot of the UI tree to
 *    stdout, and the runtime reads event commands from stdin:
 *        click <button label>
 *        type <field key> <value>
 *        toggle <checkbox key>
 *        help | quit
 *    After each event the UI is re-rendered, so state changes are visible
 *    in the next snapshot. This backend is what tests and CI use.
 *
 * GTK is used through hand-written declarations (no GTK headers are
 * required) and linked with -lgtk-3 etc. When GTK is not available at
 * link time the program is built with -DNEXA_UI_NO_GTK and always runs
 * headless.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>

/* NEXA strings carry a 24-byte header (len, cap, refcount) before the
 * NUL-terminated data; a string value is a pointer to the data. A
 * refcount of 0 means immortal (a literal). Strings handed in from the
 * UI have a refcount of 1: NEXA code owns them and releases them, and
 * must never append to them in place. */
static char *nexa_dup_string(const char *s) {
    size_t len = strlen(s);
    char *block = malloc(24 + len + 1);
    if (!block) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    *(int64_t *)block = (int64_t)len;
    *(int64_t *)(block + 8) = (int64_t)len;
    *(int64_t *)(block + 16) = 1;
    memcpy(block + 24, s, len + 1);
    return block + 24;
}

/* State storage emitted by the generated code. */
extern long long __nexa_ui_state[];
/* String release helper emitted by the generated code. */
extern void __nexa_release(void *ptr);

enum { MODE_HEADLESS = 0, MODE_GTK = 1 };

static void (*g_render)(void) = NULL;
static const char *g_app_name = "NEXA";
static int g_mode = MODE_HEADLESS;
static int g_building = 0;
static int g_updating = 0;
/* Depth of nested dynamic regions (ForEach / if): while > 0, components
 * are created fresh on every render instead of reusing widget slots, so
 * a region whose item count changes cannot misalign the slot sequence. */
static int g_transient = 0;

#ifndef NEXA_UI_NO_GTK
/* GTK 3 declarations (stable C API; no headers needed). */
extern void gtk_init(int *argc, char ***argv);
extern void *gtk_window_new(int type);
extern void gtk_window_set_title(void *window, const char *title);
extern void gtk_window_set_default_size(void *window, int width, int height);
extern void gtk_container_add(void *container, void *widget);
extern void gtk_widget_show_all(void *widget);
extern void gtk_main(void);
extern void gtk_main_quit(void);
extern void *gtk_box_new(int orientation, int spacing);
extern void gtk_box_pack_start(void *box, void *child, int expand, int fill,
                               unsigned int padding);
extern void gtk_box_set_spacing(void *box, int spacing);
extern void *gtk_label_new(const char *str);
extern void gtk_label_set_text(void *label, const char *str);
extern void *gtk_button_new_with_label(const char *label);
extern void gtk_button_set_label(void *button, const char *label);
extern void *gtk_entry_new(void);
extern void gtk_entry_set_text(void *entry, const char *text);
extern const char *gtk_entry_get_text(void *entry);
extern void *gtk_check_button_new_with_label(const char *label);
extern void *gtk_toggle_button_new_with_label(const char *label);
extern int gtk_toggle_button_get_active(void *toggle_button);
extern void gtk_toggle_button_set_active(void *toggle_button, int is_active);
extern void *gtk_separator_new(int orientation);
extern void *gtk_scrolled_window_new(void *hadjustment, void *vadjustment);
extern void gtk_scrolled_window_set_policy(void *scrolled, int hpolicy,
                                           int vpolicy);
extern void *gtk_bin_get_child(void *bin);
extern void *gtk_image_new_from_file(const char *filename);
extern void gtk_widget_set_size_request(void *widget, int width, int height);
extern void gtk_widget_set_margin_top(void *widget, int margin);
extern void gtk_widget_set_margin_bottom(void *widget, int margin);
extern void gtk_widget_set_margin_start(void *widget, int margin);
extern void gtk_widget_set_margin_end(void *widget, int margin);
extern void gtk_widget_set_halign(void *widget, int align);
extern void gtk_widget_set_valign(void *widget, int align);
extern void gtk_widget_set_visible(void *widget, int visible);
extern void gtk_container_set_border_width(void *container,
                                           unsigned int border_width);
extern unsigned long g_signal_connect_data(void *instance,
                                           const char *detailed_signal,
                                           void *c_handler, void *data,
                                           void *destroy_data,
                                           int connect_flags);
/* glib: frees memory allocated by g_malloc (used as the destroy notify
 * for per-widget ForEach handler contexts). */
extern void g_free(void *mem);
extern void gtk_widget_override_background_color(void *widget, int state,
                                                 const void *rgba);
extern void gtk_widget_override_color(void *widget, int state,
                                      const void *rgba);
extern void gtk_widget_override_font(void *widget, const void *desc);
extern void *pango_font_description_new(void);
extern void pango_font_description_set_size(void *desc, int size);
extern void pango_font_description_set_weight(void *desc, int weight);
extern void pango_font_description_free(void *desc);
extern void gtk_container_foreach(void *container, void *callback,
                                  void *data);
extern void gtk_widget_destroy(void *widget);

typedef struct {
    double red, green, blue, alpha;
} GdkRGBA;

#define GTK_WINDOW_TOPLEVEL 0
#define GTK_ORIENTATION_HORIZONTAL 0
#define GTK_ORIENTATION_VERTICAL 1
#define GTK_ALIGN_FILL 0
#define GTK_ALIGN_START 1
#define GTK_ALIGN_END 2
#define GTK_ALIGN_CENTER 3
#define GTK_STATE_FLAG_NORMAL 0
#define GTK_POLICY_AUTOMATIC 1
#define GTK_POLICY_NEVER 2

/* ---- GTK widget bookkeeping (update-in-place rendering) ---- */
enum { WK_LAYOUT = 0, WK_TEXT, WK_BUTTON, WK_TEXTFIELD, WK_CHECKBOX,
       WK_SPACER, WK_DIVIDER, WK_IMAGE, WK_DYNAMIC, WK_SCROLL };

typedef struct {
    int kind;
    void *widget;
    void *handler;
    long long w;
    long long h;
} WidgetSlot;

#define MAX_WIDGETS 512
static WidgetSlot g_slots[MAX_WIDGETS];
static int g_slot_count = 0;
static int g_slot_index = 0;

static void *g_window = NULL;
static void *g_root = NULL;
static long long g_win_w = 800;
static long long g_win_h = 600;
static void *g_last_widget = NULL;

static void *g_stack[64];
static int g_stack_top = 0;

static void push_container(void *box) {
    if (g_stack_top < 64) {
        g_stack[g_stack_top++] = box;
    }
}

static void pop_container(void) {
    if (g_stack_top > 0) {
        g_stack_top--;
    }
}

static void pack_widget(void *widget) {
    if (g_stack_top > 0) {
        gtk_box_pack_start(g_stack[g_stack_top - 1], widget, 0, 0, 0);
    }
}

static WidgetSlot *next_slot(int kind, void *widget) {
    if (g_building) {
        if (g_slot_count >= MAX_WIDGETS) {
            return NULL;
        }
        WidgetSlot *slot = &g_slots[g_slot_count++];
        slot->kind = kind;
        slot->widget = widget;
        slot->handler = NULL;
        slot->w = -1;
        slot->h = -1;
        return slot;
    }
    if (g_slot_index >= g_slot_count) {
        return NULL;
    }
    return &g_slots[g_slot_index++];
}

static WidgetSlot *find_slot(void *widget) {
    for (int i = 0; i < g_slot_count; i++) {
        if (g_slots[i].widget == widget) {
            return &g_slots[i];
        }
    }
    return NULL;
}

/* Destroy every child of a container (used when a dynamic region is
 * rebuilt). Children created inside the region never took slots, so
 * there is no slot bookkeeping to undo. */
static void destroy_children(void *box) {
    gtk_container_foreach(box, (void *)gtk_widget_destroy, NULL);
}

static void on_destroy(void *widget, void *data) {
    (void)widget;
    (void)data;
    gtk_main_quit();
}

static void on_button_clicked(void *widget, void *data) {
    (void)widget;
    void (*handler)(void) = (void (*)(void))data;
    if (handler) {
        handler();
    }
    if (g_render) {
        g_render();
    }
}

static void on_entry_changed(void *entry, void *data) {
    if (g_updating) {
        return;
    }
    const char *text = gtk_entry_get_text(entry);
    void (*handler)(const char *) = (void (*)(const char *))data;
    if (handler) {
        handler(nexa_dup_string(text ? text : ""));
    }
    if (g_render) {
        g_render();
    }
}

static void on_check_toggled(void *button, void *data) {
    if (g_updating) {
        return;
    }
    int active = gtk_toggle_button_get_active(button);
    void (*handler)(int) = (void (*)(int))data;
    if (handler) {
        handler(active);
    }
    if (g_render) {
        g_render();
    }
}

/* ForEach handler context for GTK signal dispatch: a snapshot of the
 * template's item/index values, captured while the template runs for
 * one element. The struct is freed by g_free when the widget is
 * destroyed (passed as the signal's destroy notify). */
typedef struct {
    void *handler;
    long long item;
    long long index;
    long long item_slot;
    long long index_slot;
} UiHandlerCtx;

static UiHandlerCtx *make_handler_ctx(void *handler, long long item_slot,
                                      long long index_slot) {
    UiHandlerCtx *ctx = malloc(sizeof(*ctx));
    if (!ctx) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    ctx->handler = handler;
    /* Snapshot the slots now: while the template runs for one element
     * they hold that element's values; after the render they hold the
     * last element's. */
    ctx->item = (item_slot >= 0) ? __nexa_ui_state[item_slot] : 0;
    ctx->index = (index_slot >= 0) ? __nexa_ui_state[index_slot] : 0;
    ctx->item_slot = item_slot;
    ctx->index_slot = index_slot;
    return ctx;
}

static void restore_handler_ctx(UiHandlerCtx *ctx) {
    if (ctx->item_slot >= 0 && ctx->index_slot >= 0) {
        __nexa_ui_state[ctx->item_slot] = ctx->item;
        __nexa_ui_state[ctx->index_slot] = ctx->index;
    }
}

static void on_button_clicked_ctx(void *widget, void *data) {
    (void)widget;
    UiHandlerCtx *ctx = (UiHandlerCtx *)data;
    if (!ctx) {
        return;
    }
    restore_handler_ctx(ctx);
    void (*handler)(void) = (void (*)(void))ctx->handler;
    if (handler) {
        handler();
    }
    if (g_render) {
        g_render();
    }
}

static void on_entry_changed_ctx(void *entry, void *data) {
    if (g_updating) {
        return;
    }
    UiHandlerCtx *ctx = (UiHandlerCtx *)data;
    if (!ctx) {
        return;
    }
    restore_handler_ctx(ctx);
    const char *text = gtk_entry_get_text(entry);
    void (*handler)(const char *) = (void (*)(const char *))ctx->handler;
    if (handler) {
        handler(nexa_dup_string(text ? text : ""));
    }
    if (g_render) {
        g_render();
    }
}

static void on_check_toggled_ctx(void *button, void *data) {
    if (g_updating) {
        return;
    }
    UiHandlerCtx *ctx = (UiHandlerCtx *)data;
    if (!ctx) {
        return;
    }
    restore_handler_ctx(ctx);
    int active = gtk_toggle_button_get_active(button);
    void (*handler)(int) = (void (*)(int))ctx->handler;
    if (handler) {
        handler(active);
    }
    if (g_render) {
        g_render();
    }
}

static void ui_text_value(const char *text) {
    if (g_transient > 0) {
        void *label = gtk_label_new(text ? text : "");
        pack_widget(label);
        g_last_widget = label;
    } else if (g_building) {
        void *label = gtk_label_new(text ? text : "");
        pack_widget(label);
        next_slot(WK_TEXT, label);
        g_last_widget = label;
    } else {
        WidgetSlot *slot = next_slot(WK_TEXT, NULL);
        if (slot && slot->widget) {
            gtk_label_set_text(slot->widget, text ? text : "");
            g_last_widget = slot->widget;
        }
    }
}

static void apply_margins(void *widget, int value) {
    gtk_widget_set_margin_top(widget, value);
    gtk_widget_set_margin_bottom(widget, value);
    gtk_widget_set_margin_start(widget, value);
    gtk_widget_set_margin_end(widget, value);
}

/* Per-widget font state: font_size and bold arrive as separate props,
 * so both are remembered and applied together. Entries are keyed by
 * widget pointer; props are re-emitted every render, so a reused
 * address gets its values overwritten before it is shown. */
typedef struct {
    void *widget;
    int size;
    int bold;
} FontState;

#define MAX_FONT_STATES 512
static FontState g_fonts[MAX_FONT_STATES];
static int g_font_count = 0;

static FontState *font_state(void *widget) {
    for (int i = 0; i < g_font_count; i++) {
        if (g_fonts[i].widget == widget) {
            return &g_fonts[i];
        }
    }
    if (g_font_count >= MAX_FONT_STATES) {
        return NULL;
    }
    FontState *st = &g_fonts[g_font_count++];
    st->widget = widget;
    st->size = 0;
    st->bold = 0;
    return st;
}

static void apply_font(void *widget) {
    FontState *st = font_state(widget);
    if (!st) {
        return;
    }
    void *desc = pango_font_description_new();
    if (st->size > 0) {
        pango_font_description_set_size(desc, st->size * 1024);
    }
    pango_font_description_set_weight(desc, st->bold ? 700 : 400);
    gtk_widget_override_font(widget, desc);
    pango_font_description_free(desc);
}

static int parse_rrggbb(const char *s, GdkRGBA *rgba) {
    if (!s || s[0] != '#' || strlen(s) != 7) {
        return 0;
    }
    unsigned int rgb = (unsigned int)strtoul(s + 1, NULL, 16);
    rgba->red = ((rgb >> 16) & 0xff) / 255.0;
    rgba->green = ((rgb >> 8) & 0xff) / 255.0;
    rgba->blue = (rgb & 0xff) / 255.0;
    rgba->alpha = 1.0;
    return 1;
}

static void apply_int_prop(const char *name, long long v) {
    if (!g_last_widget) {
        return;
    }
    if (g_last_widget == g_window) {
        if (strcmp(name, "width") == 0) {
            g_win_w = v;
        } else if (strcmp(name, "height") == 0) {
            g_win_h = v;
        } else {
            return;
        }
        gtk_window_set_default_size(g_window, (int)g_win_w, (int)g_win_h);
        return;
    }
    WidgetSlot *slot = find_slot(g_last_widget);
    if (strcmp(name, "width") == 0) {
        if (slot) {
            slot->w = v;
        }
        gtk_widget_set_size_request(g_last_widget, (int)v,
                                    slot && slot->h >= 0 ? (int)slot->h : -1);
    } else if (strcmp(name, "height") == 0) {
        if (slot) {
            slot->h = v;
        }
        gtk_widget_set_size_request(g_last_widget,
                                    slot && slot->w >= 0 ? (int)slot->w : -1,
                                    (int)v);
    } else if (strcmp(name, "spacing") == 0) {
        if (slot && slot->kind == WK_LAYOUT) {
            gtk_box_set_spacing(g_last_widget, (int)v);
        }
    } else if (strcmp(name, "padding") == 0) {
        if (slot && slot->kind == WK_LAYOUT) {
            gtk_container_set_border_width(g_last_widget, (unsigned)v);
        } else {
            apply_margins(g_last_widget, (int)v);
        }
    } else if (strcmp(name, "margin") == 0) {
        apply_margins(g_last_widget, (int)v);
    } else if (strcmp(name, "font_size") == 0) {
        FontState *st = font_state(g_last_widget);
        if (st) {
            st->size = (int)v;
            apply_font(g_last_widget);
        }
    }
}
#endif /* !NEXA_UI_NO_GTK */

/* ---- Headless registry: interactive nodes, keyed for stdin events ---- */
enum { HK_BUTTON = 0, HK_TEXTFIELD, HK_CHECKBOX, HK_TAB };

typedef struct {
    int kind;
    const char *key;
    void *handler;
    long long state_slot;
    /* ForEach context, captured when a handler inside a template is
     * registered: the snapshot values of the template's item/index
     * state slots, restored into those slots before the handler runs,
     * so the handler sees its own row's item instead of the
     * last-rendered element's. has_ctx == 0 means a plain
     * (non-template) registration. */
    int has_ctx;
    long long item;
    long long index;
    long long item_slot;
    long long index_slot;
} HeadlessEntry;

#define MAX_HEADLESS 256
static HeadlessEntry g_headless[MAX_HEADLESS];
static int g_headless_count = 0;

static HeadlessEntry *find_headless(int kind, const char *key) {
    for (int i = 0; i < g_headless_count; i++) {
        if (g_headless[i].kind == kind && strcmp(g_headless[i].key, key) == 0) {
            return &g_headless[i];
        }
    }
    return NULL;
}

/* Restore a registered handler's ForEach context into the state slots
 * before the handler runs. */
static void restore_headless_ctx(HeadlessEntry *e) {
    if (e->has_ctx && e->item_slot >= 0 && e->index_slot >= 0) {
        __nexa_ui_state[e->item_slot] = e->item;
        __nexa_ui_state[e->index_slot] = e->index;
    }
}

/* Headless keys are copied: a generated button label can be a computed
 * (owned) string that the generated code releases right after the
 * widget call, so storing the raw pointer would dangle and later
 * allocations would reuse the buffer (a click could then hit the wrong
 * handler or no handler at all). Keys are freed in
 * nexa_ui_begin_render before the count is reset. */
static char *dup_headless_key(const char *key) {
    if (!key) {
        key = "";
    }
    size_t len = strlen(key);
    char *copy = malloc(len + 1);
    if (!copy) {
        fprintf(stderr, "out of memory\n");
        exit(1);
    }
    memcpy(copy, key, len + 1);
    return copy;
}

static void register_headless_ctx(int kind, const char *key, void *handler,
                                  long long state_slot, long long item_slot,
                                  long long index_slot) {
    if (g_headless_count >= MAX_HEADLESS) {
        return;
    }
    HeadlessEntry *e = &g_headless[g_headless_count];
    e->kind = kind;
    e->key = dup_headless_key(key);
    e->handler = handler;
    e->state_slot = state_slot;
    e->has_ctx = (item_slot >= 0 && index_slot >= 0);
    /* Snapshot the slots now: while the template runs for one element
     * they hold that element's values; after the render they hold the
     * last element's. */
    e->item = e->has_ctx ? __nexa_ui_state[item_slot] : 0;
    e->index = e->has_ctx ? __nexa_ui_state[index_slot] : 0;
    e->item_slot = item_slot;
    e->index_slot = index_slot;
    g_headless_count++;
}

static void register_headless(int kind, const char *key, void *handler,
                              long long state_slot) {
    register_headless_ctx(kind, key, handler, state_slot, -1, -1);
}

/* ---- Public API used by generated code ---- */

void nexa_ui_init(void (*render)(void), const char *app_name) {
    g_render = render;
    if (app_name) {
        g_app_name = app_name;
    }
    const char *headless = getenv("NEXA_UI_HEADLESS");
    if (headless && strcmp(headless, "1") == 0) {
        g_mode = MODE_HEADLESS;
        return;
    }
#ifdef NEXA_UI_NO_GTK
    g_mode = MODE_HEADLESS;
    if (getenv("DISPLAY") || getenv("WAYLAND_DISPLAY")) {
        fprintf(stderr,
                "NEXA UI: windowed backend is unavailable in this build; "
                "running headless.\n");
    }
#else
    if (getenv("DISPLAY") || getenv("WAYLAND_DISPLAY")) {
        g_mode = MODE_GTK;
        gtk_init(NULL, NULL);
    } else {
        g_mode = MODE_HEADLESS;
    }
#endif
}

void nexa_ui_run(void) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        g_building = 1;
        if (g_render) {
            g_render();
        }
        g_building = 0;
        if (g_window) {
            gtk_widget_show_all(g_window);
        }
        gtk_main();
#endif
        return;
    }

    /* Headless event loop: snapshot, then one command per stdin line. */
    if (g_render) {
        g_render();
    }
    fflush(stdout);
    char line[4096];
    for (;;) {
        if (!fgets(line, sizeof line, stdin)) {
            break;
        }
        size_t len = strlen(line);
        while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r')) {
            line[--len] = '\0';
        }
        if (len == 0) {
            continue;
        }
        if (strcmp(line, "quit") == 0 || strcmp(line, "exit") == 0) {
            break;
        }
        if (strcmp(line, "help") == 0) {
            fputs("Commands: click <label> | type <key> <value> | toggle <key> | quit\n",
                  stdout);
            fflush(stdout);
            continue;
        }
        if (strncmp(line, "click ", 6) == 0) {
            const char *key = line + 6;
            HeadlessEntry *e = find_headless(HK_BUTTON, key);
            if (!e) {
                e = find_headless(HK_TAB, key);
                if (!e) {
                    fprintf(stderr, "Unknown button: %s\n", key);
                    continue;
                }
                /* Tab click: set the bound String state to the label. */
                if (e->state_slot >= 0) {
                    char *old = (char *)__nexa_ui_state[e->state_slot];
                    __nexa_ui_state[e->state_slot] =
                        (long long)nexa_dup_string(e->key);
                    if (old) {
                        __nexa_release(old);
                    }
                }
                if (g_render) {
                    g_render();
                }
                fflush(stdout);
                continue;
            }
            restore_headless_ctx(e);
            void (*handler)(void) = (void (*)(void))e->handler;
            if (handler) {
                handler();
            }
            if (g_render) {
                g_render();
            }
            fflush(stdout);
        } else if (strncmp(line, "type ", 5) == 0) {
            char *rest = line + 5;
            char *sp = strchr(rest, ' ');
            if (!sp) {
                fprintf(stderr, "Usage: type <key> <value>\n");
                continue;
            }
            *sp = '\0';
            const char *value = sp + 1;
            HeadlessEntry *e = find_headless(HK_TEXTFIELD, rest);
            if (!e) {
                fprintf(stderr, "Unknown text field: %s\n", rest);
                continue;
            }
            restore_headless_ctx(e);
            void (*handler)(const char *) = (void (*)(const char *))e->handler;
            if (handler) {
                handler(nexa_dup_string(value));
            }
            if (g_render) {
                g_render();
            }
            fflush(stdout);
        } else if (strncmp(line, "toggle ", 7) == 0) {
            const char *key = line + 7;
            HeadlessEntry *e = find_headless(HK_CHECKBOX, key);
            if (!e) {
                fprintf(stderr, "Unknown checkbox: %s\n", key);
                continue;
            }
            restore_headless_ctx(e);
            long long current = 0;
            if (e->state_slot >= 0) {
                current = __nexa_ui_state[e->state_slot];
            }
            void (*handler)(int) = (void (*)(int))e->handler;
            if (handler) {
                handler((int)(current ^ 1));
            }
            if (g_render) {
                g_render();
            }
            fflush(stdout);
        } else {
            fprintf(stderr, "Unknown UI command: %s\n", line);
        }
    }
}

void nexa_ui_begin_render(void) {
    /* Keys were copied by register_headless_ctx; free them now that
     * this render's registry is discarded. */
    for (int i = 0; i < g_headless_count; i++) {
        free((void *)g_headless[i].key);
        g_headless[i].key = "";
    }
    g_headless_count = 0;
#ifndef NEXA_UI_NO_GTK
    g_slot_index = 0;
    g_stack_top = 0;
    g_transient = 0;
#endif
}

void nexa_ui_window(const char *title, int w, int h) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    g_win_w = w;
    g_win_h = h;
    if (g_building) {
        g_window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
        gtk_window_set_title(g_window, title ? title : g_app_name);
        gtk_window_set_default_size(g_window, w, h);
        g_signal_connect_data(g_window, "destroy", (void *)on_destroy, NULL,
                              NULL, 0);
        g_root = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        gtk_container_add(g_window, g_root);
        g_stack_top = 0;
        push_container(g_root);
        g_last_widget = g_window;
    } else {
        if (g_window) {
            gtk_window_set_title(g_window, title ? title : g_app_name);
            gtk_window_set_default_size(g_window, w, h);
        }
        g_stack_top = 0;
        if (g_root) {
            push_container(g_root);
        }
        g_last_widget = g_window;
    }
#endif
}

void nexa_ui_begin_layout(int kind) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (kind == 3) {
        /* Scroll: a GtkScrolledWindow (vertical scrolling) holding one
         * vertical box that children pack into. The slot (when static)
         * is the scrolled window; props like height apply to it. */
        if (g_transient > 0 || g_building) {
            void *scrolled = gtk_scrolled_window_new(NULL, NULL);
            gtk_scrolled_window_set_policy(scrolled, GTK_POLICY_NEVER,
                                           GTK_POLICY_AUTOMATIC);
            void *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
            gtk_container_add(scrolled, box);
            pack_widget(scrolled);
            if (g_transient == 0) {
                next_slot(WK_SCROLL, scrolled);
            }
            push_container(box);
            g_last_widget = scrolled;
        } else {
            WidgetSlot *slot = next_slot(WK_SCROLL, NULL);
            if (slot && slot->widget) {
                void *box = gtk_bin_get_child(slot->widget);
                if (box) {
                    push_container(box);
                }
                g_last_widget = slot->widget;
            }
        }
        return;
    }
    if (g_transient > 0) {
        void *box = gtk_box_new(kind == 1 ? GTK_ORIENTATION_HORIZONTAL
                                          : GTK_ORIENTATION_VERTICAL,
                                0);
        pack_widget(box);
        push_container(box);
        g_last_widget = box;
    } else if (g_building) {
        void *box = gtk_box_new(kind == 1 ? GTK_ORIENTATION_HORIZONTAL
                                          : GTK_ORIENTATION_VERTICAL,
                                0);
        pack_widget(box);
        next_slot(WK_LAYOUT, box);
        push_container(box);
        g_last_widget = box;
    } else {
        WidgetSlot *slot = next_slot(WK_LAYOUT, NULL);
        if (slot && slot->widget) {
            push_container(slot->widget);
            g_last_widget = slot->widget;
        }
    }
#endif
}

void nexa_ui_end_layout(void) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    pop_container();
#endif
}

/* ---- Dynamic regions (ForEach / if): rebuilt on every render ----
 *
 * A dynamic region is a container with ONE stable slot. On every render
 * its children are destroyed and re-created fresh (transient mode), so
 * the region's contents may change shape or count freely — the slot
 * sequence of the surrounding static tree never shifts. A region nested
 * inside another dynamic region takes no slot at all: its parent is
 * rebuilt every render anyway, so the nested container is fresh too.
 * Stateful widgets (TextField, Checkbox) inside a region lose focus on
 * re-render in GTK mode; that is a documented limitation. In headless
 * mode these are no-ops: the snapshot is printed by generated code. */
void nexa_ui_begin_dynamic(void) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (g_transient > 0) {
        void *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        pack_widget(box);
        push_container(box);
        g_last_widget = box;
    } else if (g_building) {
        void *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        pack_widget(box);
        next_slot(WK_DYNAMIC, box);
        push_container(box);
        g_last_widget = box;
    } else {
        WidgetSlot *slot = next_slot(WK_DYNAMIC, NULL);
        if (slot && slot->widget) {
            destroy_children(slot->widget);
            push_container(slot->widget);
            g_last_widget = slot->widget;
        }
    }
    g_transient++;
#endif
}

void nexa_ui_end_dynamic(void) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    pop_container();
    if (g_transient > 0) {
        g_transient--;
    }
#endif
}

/* Render an array as a repeated template: calls fn(element, index) once
 * per element. Array elements are 8-byte slots, so the element value is
 * read as a plain 64-bit word whatever its type. The template is emitted
 * by generated code as a function like an event handler. The region is
 * opened even for an empty array so the slot sequence stays stable. */
void nexa_ui_foreach(void *arr, long long len,
                     void (*fn)(long long, long long)) {
    nexa_ui_begin_dynamic();
    if (arr && fn && len > 0) {
        long long *elems = (long long *)arr;
        for (long long i = 0; i < len; i++) {
            fn(elems[i], i);
        }
    }
    nexa_ui_end_dynamic();
}

/* ---- Tabs: tab bar bound to a String state (UI 1.6 slice 4) ---- */
#ifndef NEXA_UI_NO_GTK
typedef struct {
    long long slot;
    char *value;
} TabCtx;

static void free_tab_ctx(void *p) {
    TabCtx *ctx = (TabCtx *)p;
    if (ctx) {
        free(ctx->value);
        free(ctx);
    }
}

static void on_tab_toggled(void *button, void *data) {
    if (g_updating) {
        return;
    }
    TabCtx *ctx = (TabCtx *)data;
    if (!ctx) {
        return;
    }
    if (!gtk_toggle_button_get_active(button)) {
        /* Clicking the selected tab toggles it off visually; re-render
         * to restore it (the state never changed). */
        if (g_render) {
            g_render();
        }
        return;
    }
    char *old = (char *)__nexa_ui_state[ctx->slot];
    __nexa_ui_state[ctx->slot] = (long long)nexa_dup_string(ctx->value);
    if (old) {
        __nexa_release(old);
    }
    if (g_render) {
        g_render();
    }
}
#endif

/* Render a row of tab buttons; clicking one sets the bound String
 * state (at `slot`) to that label. The whole bar lives in a dynamic
 * region, so it is rebuilt on every render and the selected tab
 * always reflects `current`. Headless: each label is registered for
 * `click <label>`. */
void nexa_ui_tabs(const char **labels, long long len, long long slot,
                  const char *current) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        nexa_ui_begin_dynamic();
        void *box = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 4);
        pack_widget(box);
        push_container(box);
        for (long long i = 0; i < len; i++) {
            const char *label = labels[i] ? labels[i] : "";
            void *btn = gtk_toggle_button_new_with_label(label);
            if (current && strcmp(current, label) == 0) {
                gtk_toggle_button_set_active(btn, 1);
            }
            pack_widget(btn);
            TabCtx *ctx = malloc(sizeof(*ctx));
            if (!ctx) {
                fprintf(stderr, "out of memory\n");
                exit(1);
            }
            ctx->slot = slot;
            ctx->value = dup_headless_key(label);
            g_signal_connect_data(btn, "toggled", (void *)on_tab_toggled,
                                  ctx, (void *)free_tab_ctx, 0);
        }
        pop_container();
        g_last_widget = box;
        nexa_ui_end_dynamic();
#endif
        return;
    }
    for (long long i = 0; i < len; i++) {
        register_headless(HK_TAB, labels[i] ? labels[i] : "", NULL, slot);
    }
}

void nexa_ui_text_str(const char *s) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    ui_text_value(s ? s : "");
#endif
}

void nexa_ui_text_int(long long v) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    char buf[64];
    snprintf(buf, sizeof buf, "%lld", v);
    ui_text_value(buf);
#endif
}

/* Format a float the way print() does: %.17g, but with ".0" appended
 * when the text has no '.', exponent or nan/inf marker, so whole-valued
 * floats read as "4.0" rather than "4". */
static void format_float(char *buf, size_t n, double v) {
    int len = snprintf(buf, n, "%.17g", v);
    if (len < 0 || (size_t)len + 2 >= n) {
        return;
    }
    for (int i = 0; i < len; i++) {
        char c = buf[i];
        if (c == '.' || c == 'e' || c == 'E' || c == 'n' || c == 'i') {
            return;
        }
    }
    buf[len] = '.';
    buf[len + 1] = '0';
    buf[len + 2] = '\0';
}

void nexa_ui_text_float(double v) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    char buf[64];
    format_float(buf, sizeof buf, v);
    ui_text_value(buf);
#endif
}

void nexa_ui_text_bool(int v) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    ui_text_value(v ? "true" : "false");
#endif
}

/* Piecewise text building for Text(enum-with-payload): the generated
 * code appends the variant name and each payload piece, then end()
 * sets the label once. Headless mode is a no-op (the snapshot prints
 * the pieces itself). */
static char *g_text_buf = NULL;
static size_t g_text_len = 0;
static size_t g_text_cap = 0;

static void text_append(const char *s) {
    if (!s) {
        return;
    }
    size_t add = strlen(s);
    if (g_text_len + add + 1 > g_text_cap) {
        size_t cap = g_text_cap ? g_text_cap : 64;
        while (cap < g_text_len + add + 1) {
            cap *= 2;
        }
        char *next = realloc(g_text_buf, cap);
        if (!next) {
            return;
        }
        g_text_buf = next;
        g_text_cap = cap;
    }
    memcpy(g_text_buf + g_text_len, s, add + 1);
    g_text_len += add;
}

void nexa_ui_text_begin(void) {
    g_text_len = 0;
    if (g_text_buf) {
        g_text_buf[0] = '\0';
    }
}

void nexa_ui_text_append_str(const char *s) {
    if (g_mode != MODE_GTK) {
        return;
    }
    text_append(s);
}

void nexa_ui_text_append_int(long long v) {
    if (g_mode != MODE_GTK) {
        return;
    }
    char buf[64];
    snprintf(buf, sizeof buf, "%lld", v);
    text_append(buf);
}

void nexa_ui_text_append_float(double v) {
    if (g_mode != MODE_GTK) {
        return;
    }
    char buf[64];
    format_float(buf, sizeof buf, v);
    text_append(buf);
}

void nexa_ui_text_append_bool(int v) {
    if (g_mode != MODE_GTK) {
        return;
    }
    text_append(v ? "true" : "false");
}

void nexa_ui_text_end(void) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    ui_text_value(g_text_buf ? g_text_buf : "");
#endif
}

void nexa_ui_button(const char *label, void (*handler)(void)) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        if (g_transient > 0) {
            void *btn = gtk_button_new_with_label(label ? label : "");
            pack_widget(btn);
            if (handler) {
                g_signal_connect_data(btn, "clicked",
                                      (void *)on_button_clicked,
                                      (void *)handler, NULL, 0);
            }
            g_last_widget = btn;
        } else if (g_building) {
            void *btn = gtk_button_new_with_label(label ? label : "");
            pack_widget(btn);
            WidgetSlot *slot = next_slot(WK_BUTTON, btn);
            if (slot) {
                slot->handler = (void *)handler;
            }
            if (handler) {
                g_signal_connect_data(btn, "clicked",
                                      (void *)on_button_clicked,
                                      (void *)handler, NULL, 0);
            }
            g_last_widget = btn;
        } else {
            WidgetSlot *slot = next_slot(WK_BUTTON, NULL);
            if (slot && slot->widget) {
                gtk_button_set_label(slot->widget, label ? label : "");
                g_last_widget = slot->widget;
            }
        }
#endif
        return;
    }
    register_headless(HK_BUTTON, label, (void *)handler, -1);
}

/* Button inside a ForEach template: captures this row's item/index
 * (the slots hold the current element's values while the template
 * runs) and restores them before the handler runs, so the handler
 * acts on its own row instead of the last-rendered element. Outside
 * a dynamic region this behaves like nexa_ui_button. */
void nexa_ui_button_ctx(const char *label, void (*handler)(void),
                        long long item_slot, long long index_slot) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        if (g_transient > 0) {
            void *btn = gtk_button_new_with_label(label ? label : "");
            pack_widget(btn);
            if (handler) {
                UiHandlerCtx *ctx =
                    make_handler_ctx((void *)handler, item_slot, index_slot);
                g_signal_connect_data(btn, "clicked",
                                      (void *)on_button_clicked_ctx, ctx,
                                      (void *)g_free, 0);
            }
            g_last_widget = btn;
        } else {
            nexa_ui_button(label, handler);
        }
#endif
        return;
    }
    register_headless_ctx(HK_BUTTON, label, (void *)handler, -1, item_slot,
                          index_slot);
}

void nexa_ui_textfield(const char *key, const char *value,
                       void (*handler)(const char *)) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        if (g_transient > 0) {
            void *entry = gtk_entry_new();
            gtk_entry_set_text(entry, value ? value : "");
            pack_widget(entry);
            if (handler) {
                g_signal_connect_data(entry, "changed",
                                      (void *)on_entry_changed,
                                      (void *)handler, NULL, 0);
            }
            g_last_widget = entry;
        } else if (g_building) {
            void *entry = gtk_entry_new();
            gtk_entry_set_text(entry, value ? value : "");
            pack_widget(entry);
            WidgetSlot *slot = next_slot(WK_TEXTFIELD, entry);
            if (slot) {
                slot->handler = (void *)handler;
            }
            if (handler) {
                g_signal_connect_data(entry, "changed",
                                      (void *)on_entry_changed,
                                      (void *)handler, NULL, 0);
            }
            g_last_widget = entry;
        } else {
            WidgetSlot *slot = next_slot(WK_TEXTFIELD, NULL);
            if (slot && slot->widget) {
                const char *cur = gtk_entry_get_text(slot->widget);
                const char *want = value ? value : "";
                if (!cur || strcmp(cur, want) != 0) {
                    g_updating = 1;
                    gtk_entry_set_text(slot->widget, want);
                    g_updating = 0;
                }
                g_last_widget = slot->widget;
            }
        }
#endif
        return;
    }
    register_headless(HK_TEXTFIELD, key, (void *)handler, -1);
}

/* TextField inside a ForEach template: same context capture as
 * nexa_ui_button_ctx (see there). Outside a dynamic region this
 * behaves like nexa_ui_textfield. */
void nexa_ui_textfield_ctx(const char *key, const char *value,
                           void (*handler)(const char *),
                           long long item_slot, long long index_slot) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        if (g_transient > 0) {
            void *entry = gtk_entry_new();
            gtk_entry_set_text(entry, value ? value : "");
            pack_widget(entry);
            if (handler) {
                UiHandlerCtx *ctx =
                    make_handler_ctx((void *)handler, item_slot, index_slot);
                g_signal_connect_data(entry, "changed",
                                      (void *)on_entry_changed_ctx, ctx,
                                      (void *)g_free, 0);
            }
            g_last_widget = entry;
        } else {
            nexa_ui_textfield(key, value, handler);
        }
#endif
        return;
    }
    register_headless_ctx(HK_TEXTFIELD, key, (void *)handler, -1, item_slot,
                          index_slot);
}

/* `key` is the bound variable's name (the headless `toggle <key>`
 * identity); `label` is what the widget shows. The one-argument
 * Checkbox(checked) form passes the key as its own label. */
void nexa_ui_checkbox(const char *key, const char *label, int checked,
                      void (*handler)(int), long long state_slot) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        if (g_transient > 0) {
            void *btn = gtk_check_button_new_with_label(label ? label : "");
            gtk_toggle_button_set_active(btn, checked ? 1 : 0);
            pack_widget(btn);
            if (handler) {
                g_signal_connect_data(btn, "toggled",
                                      (void *)on_check_toggled,
                                      (void *)handler, NULL, 0);
            }
            g_last_widget = btn;
        } else if (g_building) {
            void *btn = gtk_check_button_new_with_label(label ? label : "");
            gtk_toggle_button_set_active(btn, checked ? 1 : 0);
            pack_widget(btn);
            WidgetSlot *slot = next_slot(WK_CHECKBOX, btn);
            if (slot) {
                slot->handler = (void *)handler;
            }
            if (handler) {
                g_signal_connect_data(btn, "toggled",
                                      (void *)on_check_toggled,
                                      (void *)handler, NULL, 0);
            }
            g_last_widget = btn;
        } else {
            WidgetSlot *slot = next_slot(WK_CHECKBOX, NULL);
            if (slot && slot->widget) {
                gtk_button_set_label(slot->widget, label ? label : "");
                int cur = gtk_toggle_button_get_active(slot->widget);
                if (cur != (checked ? 1 : 0)) {
                    g_updating = 1;
                    gtk_toggle_button_set_active(slot->widget,
                                                 checked ? 1 : 0);
                    g_updating = 0;
                }
                g_last_widget = slot->widget;
            }
        }
#endif
        return;
    }
    register_headless(HK_CHECKBOX, key, (void *)handler, state_slot);
}

/* Checkbox inside a ForEach template: same context capture as
 * nexa_ui_button_ctx (see there). Outside a dynamic region this
 * behaves like nexa_ui_checkbox. */
void nexa_ui_checkbox_ctx(const char *key, const char *label, int checked,
                          void (*handler)(int), long long state_slot,
                          long long item_slot, long long index_slot) {
    if (g_mode == MODE_GTK) {
#ifndef NEXA_UI_NO_GTK
        if (g_transient > 0) {
            void *btn = gtk_check_button_new_with_label(label ? label : "");
            gtk_toggle_button_set_active(btn, checked ? 1 : 0);
            pack_widget(btn);
            if (handler) {
                UiHandlerCtx *ctx =
                    make_handler_ctx((void *)handler, item_slot, index_slot);
                g_signal_connect_data(btn, "toggled",
                                      (void *)on_check_toggled_ctx, ctx,
                                      (void *)g_free, 0);
            }
            g_last_widget = btn;
        } else {
            nexa_ui_checkbox(key, label, checked, handler, state_slot);
        }
#endif
        return;
    }
    register_headless_ctx(HK_CHECKBOX, key, (void *)handler, state_slot,
                          item_slot, index_slot);
}

void nexa_ui_spacer(void) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (g_transient > 0) {
        void *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        gtk_widget_set_size_request(box, -1, 12);
        pack_widget(box);
        g_last_widget = box;
    } else if (g_building) {
        void *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
        gtk_widget_set_size_request(box, -1, 12);
        pack_widget(box);
        next_slot(WK_SPACER, box);
        g_last_widget = box;
    } else {
        WidgetSlot *slot = next_slot(WK_SPACER, NULL);
        if (slot && slot->widget) {
            g_last_widget = slot->widget;
        }
    }
#endif
}

void nexa_ui_divider(void) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (g_transient > 0) {
        void *sep = gtk_separator_new(GTK_ORIENTATION_HORIZONTAL);
        pack_widget(sep);
        g_last_widget = sep;
    } else if (g_building) {
        void *sep = gtk_separator_new(GTK_ORIENTATION_HORIZONTAL);
        pack_widget(sep);
        next_slot(WK_DIVIDER, sep);
        g_last_widget = sep;
    } else {
        WidgetSlot *slot = next_slot(WK_DIVIDER, NULL);
        if (slot && slot->widget) {
            g_last_widget = slot->widget;
        }
    }
#endif
}

void nexa_ui_image(const char *path) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (g_transient > 0) {
        void *widget;
        FILE *f = path ? fopen(path, "rb") : NULL;
        if (f) {
            fclose(f);
            widget = gtk_image_new_from_file(path);
        } else {
            char buf[512];
            snprintf(buf, sizeof buf, "Image: %s", path ? path : "");
            widget = gtk_label_new(buf);
        }
        pack_widget(widget);
        g_last_widget = widget;
    } else if (g_building) {
        void *widget;
        FILE *f = path ? fopen(path, "rb") : NULL;
        if (f) {
            fclose(f);
            widget = gtk_image_new_from_file(path);
        } else {
            char buf[512];
            snprintf(buf, sizeof buf, "Image: %s", path ? path : "");
            widget = gtk_label_new(buf);
        }
        pack_widget(widget);
        next_slot(WK_IMAGE, widget);
        g_last_widget = widget;
    } else {
        WidgetSlot *slot = next_slot(WK_IMAGE, NULL);
        if (slot && slot->widget) {
            g_last_widget = slot->widget;
        }
    }
#endif
}

void nexa_ui_prop_int(const char *name, long long v) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    apply_int_prop(name, v);
#endif
}

void nexa_ui_prop_float(const char *name, double v) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    apply_int_prop(name, (long long)v);
#endif
}

void nexa_ui_prop_str(const char *name, const char *s) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (!g_last_widget || !name) {
        return;
    }
    GdkRGBA rgba;
    if (strcmp(name, "background") == 0 && parse_rrggbb(s, &rgba)) {
        gtk_widget_override_background_color(g_last_widget,
                                             GTK_STATE_FLAG_NORMAL, &rgba);
    } else if (strcmp(name, "color") == 0 && parse_rrggbb(s, &rgba)) {
        gtk_widget_override_color(g_last_widget, GTK_STATE_FLAG_NORMAL,
                                  &rgba);
    } else if (strcmp(name, "align") == 0 && s) {
        if (strcmp(s, "left") == 0) {
            gtk_widget_set_halign(g_last_widget, GTK_ALIGN_START);
        } else if (strcmp(s, "right") == 0) {
            gtk_widget_set_halign(g_last_widget, GTK_ALIGN_END);
        } else if (strcmp(s, "center") == 0 || strcmp(s, "middle") == 0) {
            gtk_widget_set_halign(g_last_widget, GTK_ALIGN_CENTER);
            gtk_widget_set_valign(g_last_widget, GTK_ALIGN_CENTER);
        } else if (strcmp(s, "top") == 0) {
            gtk_widget_set_valign(g_last_widget, GTK_ALIGN_START);
        } else if (strcmp(s, "bottom") == 0) {
            gtk_widget_set_valign(g_last_widget, GTK_ALIGN_END);
        }
    }
#endif
}

void nexa_ui_prop_bool(const char *name, int v) {
    if (g_mode != MODE_GTK) {
        return;
    }
#ifndef NEXA_UI_NO_GTK
    if (g_last_widget && name && strcmp(name, "visible") == 0) {
        gtk_widget_set_visible(g_last_widget, v ? 1 : 0);
    } else if (g_last_widget && name && strcmp(name, "bold") == 0) {
        FontState *st = font_state(g_last_widget);
        if (st) {
            st->bold = v ? 1 : 0;
            apply_font(g_last_widget);
        }
    }
#endif
}

/* ---- Snapshot printing (headless backend; no-ops when windowed) ---- */

void nexa_ui_indent(int depth) {
    if (g_mode == MODE_GTK) {
        return;
    }
    for (int i = 0; i < depth; i++) {
        fputs("  ", stdout);
    }
}

void nexa_ui_print_str(const char *s) {
    if (g_mode == MODE_GTK) {
        return;
    }
    fputs(s ? s : "", stdout);
}

void nexa_ui_print_int(long long v) {
    if (g_mode == MODE_GTK) {
        return;
    }
    printf("%lld", v);
}

void nexa_ui_print_float(double v) {
    if (g_mode == MODE_GTK) {
        return;
    }
    char buf[64];
    format_float(buf, sizeof buf, v);
    fputs(buf, stdout);
}

void nexa_ui_print_bool(int v) {
    if (g_mode == MODE_GTK) {
        return;
    }
    fputs(v ? "true" : "false", stdout);
}

void nexa_ui_print_nl(void) {
    if (g_mode == MODE_GTK) {
        return;
    }
    putchar('\n');
}
