#include "eekboard/eekboard-context-service.h"
#include "wayland.h"
#include "panel.h"

void squeek_menu_show(void);
void squeek_menu_hide(void);


// Called from rust
/// Destroys the widget
void
panel_manager_hide(struct panel_manager *self)
{
    squeek_menu_hide ();
    if (self->window) {
        gtk_widget_hide (GTK_WIDGET (self->window));
    }
}

static void
on_destroy (struct panel_manager *self, GtkWidget *widget)
{
    g_assert (widget == GTK_WIDGET(self->window));
    panel_manager_hide(self);
}


/// panel::Manager. Only needed for this callback
struct squeek_panel_manager;

/// Calls back into Rust
void squeek_panel_manager_configured(struct squeek_panel_manager *mgr, uint32_t width, uint32_t height);

static void
on_surface_configure(struct squeek_panel_manager *self, PhoshLayerSurface *surface)
{
    gint width;
    gint height;
    g_return_if_fail (PHOSH_IS_LAYER_SURFACE (surface));

    g_object_get(G_OBJECT(surface),
                 "configured-width", &width,
                 "configured-height", &height,
                 NULL);
    squeek_panel_manager_configured(self, width, height);
}

/* squeekboard-omamobile: the suggestion strip above the keys.
 * Rust (submission.rs) fills it through squeek_suggestions_set
 * and gets taps through submission_pick_suggestion. */

/// Defined in Rust: logical height of the strip, 0 when it is off
uint32_t squeek_suggestions_strip_height(void);
void submission_pick_suggestion(struct submission *submission, uint32_t index);
void submission_hold_suggestion(struct submission *submission, uint32_t index);

static GtkWidget *suggestion_buttons[3];
static struct submission *suggestion_submission;
static GtkWidget *suggestion_box;

static const char SUGGESTIONS_CSS[] =
    "#squeek-suggestions {"
    "  background-color: mix(@theme_base_color, @theme_fg_color, 0.1);"
    "  padding: 0 4px;"
    "}"
    "#squeek-suggestions button {"
    "  background: none; border: none; box-shadow: none;"
    "  color: @theme_fg_color; font-size: 1.1em; padding: 0 6px; min-height: 0;"
    "  border-radius: 6px;"
    "}"
    "#squeek-suggestions button:active { background: alpha(@theme_fg_color, 0.11); }"
    "#squeek-suggestions button.bold { font-weight: bold; }"
    "#squeek-suggestions separator { background: alpha(@theme_fg_color, 0.15); margin: 8px 0; min-width: 1px; }";

/* GTK's buttons follow only the first finger on the screen: GDK marks that one
 * as moving the pointer. GDK never hears of a finger that was lifted after
 * another one had touched some other window (Hyprland sends every lift to the
 * window touched last). From then on no finger is the first one, and the
 * buttons stay dead until the process restarts, while the keys, which take any
 * finger, go on working (seen on the 7T, 2026-12-24). A second thumb that is
 * still on a key does the same for a moment. So the buttons here take their
 * touches themselves, and GTK's own handling only sees a mouse. */
static struct { GtkWidget *button; GdkEventSequence *finger; } touched;
/// A thumb rolls a little on its way up
#define TOUCH_SLACK 12.0

static gboolean
on_button_touch (GtkWidget *button, GdkEventTouch *event, gpointer data)
{
    // (what to do when the finger comes down and leaves, for the bar only)
    void (*begins)(GtkButton*, gpointer) = g_object_get_data (G_OBJECT(button), "touch-begins");
    void (*ends)(GtkButton*, gpointer) = g_object_get_data (G_OBJECT(button), "touch-ends");
    if (event->type == GDK_TOUCH_BEGIN) {
        if (touched.button) {
            gtk_widget_unset_state_flags (touched.button, GTK_STATE_FLAG_ACTIVE);
        }
        touched.button = button;
        touched.finger = event->sequence;
        gtk_widget_set_state_flags (button, GTK_STATE_FLAG_ACTIVE, FALSE);
        if (begins) { begins (GTK_BUTTON(button), data); }
        return TRUE;
    }
    if (touched.button != button || touched.finger != event->sequence) {
        return TRUE;
    }
    if (event->type == GDK_TOUCH_UPDATE) {
        return TRUE;
    }
    touched.button = NULL;
    touched.finger = NULL;
    gtk_widget_unset_state_flags (button, GTK_STATE_FLAG_ACTIVE);
    gboolean inside = event->x >= -TOUCH_SLACK && event->y >= -TOUCH_SLACK
        && event->x < gtk_widget_get_allocated_width (button) + TOUCH_SLACK
        && event->y < gtk_widget_get_allocated_height (button) + TOUCH_SLACK;
    if (event->type == GDK_TOUCH_END && inside) {
        g_signal_emit_by_name (button, "clicked");
    } else if (ends) {
        ends (GTK_BUTTON(button), data);
    }
    return TRUE;
}

/* Where a finger is.
 *
 * GDK keeps for every finger the window it came down on, until it lifts. A
 * compositor may send a lift to another client (Hyprland: to the one touched
 * last), and then the entry stays. From there on GDK gives every touch to the
 * window of the touch before it, for as long as the keyboard runs: a word on
 * the bar takes two taps, and the next key is lost. So a finger that comes
 * down is looked up here, by its place, and belongs to that window until it
 * lifts. Where GDK is right nothing is changed. */

/// finger -> GdkWindow
static GHashTable *finger_windows;

/// The innermost visible window at x, y, which become places in it
static GdkWindow *
window_at (GdkWindow *window, double *x, double *y)
{
    for (;;) {
        GdkWindow *inner = NULL;
        // (topmost first)
        for (GList *l = gdk_window_peek_children (window); l && !inner; l = l->next) {
            GdkWindow *child = l->data;
            double cx, cy;
            if (!gdk_window_is_visible (child) || gdk_window_get_pass_through (child)) {
                continue;
            }
            gdk_window_coords_from_parent (child, *x, *y, &cx, &cy);
            if (cx >= 0 && cy >= 0 && cx < gdk_window_get_width (child) && cy < gdk_window_get_height (child)) {
                inner = child;
                *x = cx;
                *y = cy;
            }
        }
        if (!inner) {
            return window;
        }
        window = inner;
    }
}

static void
put_touch_in_place (GdkEventTouch *touch)
{
    if (!touch->window || gdk_window_is_destroyed (touch->window)) {
        return;
    }
    GdkWindow *top = gdk_window_get_toplevel (touch->window);
    // the place within the toplevel, whichever window GDK chose
    double x = touch->x, y = touch->y;
    for (GdkWindow *w = touch->window; w != top; w = gdk_window_get_parent (w)) {
        gdk_window_coords_to_parent (w, x, y, &x, &y);
    }
    GdkWindow *target;
    if (touch->type == GDK_TOUCH_BEGIN) {
        target = window_at (top, &x, &y);
        g_hash_table_insert (finger_windows, touch->sequence, g_object_ref (target));
    } else {
        target = g_hash_table_lookup (finger_windows, touch->sequence);
        if (!target || gdk_window_is_destroyed (target) || gdk_window_get_toplevel (target) != top) {
            return;
        }
        // from the toplevel down to it
        GSList *path = NULL;
        for (GdkWindow *w = target; w != top; w = gdk_window_get_parent (w)) {
            path = g_slist_prepend (path, w);
        }
        for (GSList *l = path; l; l = l->next) {
            gdk_window_coords_from_parent (l->data, x, y, &x, &y);
        }
        g_slist_free (path);
    }
    if (target != touch->window) {
        g_object_ref (target);
        g_object_unref (touch->window);
        touch->window = target;
        touch->x = x;
        touch->y = y;
    }
}

static void
on_gdk_event (GdkEvent *event, gpointer data)
{
    (void)data;
    switch (event->type) {
    case GDK_TOUCH_BEGIN:
    case GDK_TOUCH_UPDATE:
    case GDK_TOUCH_END:
    case GDK_TOUCH_CANCEL:
        put_touch_in_place (&event->touch);
        break;
    default:
        break;
    }
    // (gone after this)
    gboolean over = event->type == GDK_TOUCH_END || event->type == GDK_TOUCH_CANCEL;
    GdkEventSequence *finger = over ? event->touch.sequence : NULL;
    gtk_main_do_event (event);
    if (over) {
        g_hash_table_remove (finger_windows, finger);
    }
}

static void
watch_fingers (void)
{
    if (!finger_windows) {
        finger_windows = g_hash_table_new_full (NULL, NULL, NULL, g_object_unref);
        gdk_event_handler_set (on_gdk_event, NULL, NULL);
    }
}

/// The buttons go away: with them the finger on one
static void
forget_touch (GtkWidget *button, gpointer data)
{
    (void)data;
    if (touched.button == button) {
        gtk_widget_unset_state_flags (button, GTK_STATE_FLAG_ACTIVE);
        touched.button = NULL;
        touched.finger = NULL;
    }
}

/// A held suggestion: the time still runs, or it is over and the tap is void
#define SUGGESTION_HOLD_MS 500
static guint suggestion_hold_timer;
static gboolean suggestion_was_held;

static gboolean
on_suggestion_held (gpointer data)
{
    suggestion_hold_timer = 0;
    suggestion_was_held = TRUE;
    if (suggestion_submission) {
        submission_hold_suggestion(suggestion_submission, GPOINTER_TO_UINT(data));
    }
    return G_SOURCE_REMOVE;
}

static void
on_suggestion_let_go (GtkButton *button, gpointer data)
{
    (void)button; (void)data;
    if (suggestion_hold_timer) {
        g_source_remove (suggestion_hold_timer);
        suggestion_hold_timer = 0;
    }
}

static void
on_suggestion_pressed (GtkButton *button, gpointer data)
{
    on_suggestion_let_go (button, data);
    suggestion_was_held = FALSE;
    suggestion_hold_timer = g_timeout_add (SUGGESTION_HOLD_MS, on_suggestion_held, data);
}

static void
on_suggestion_clicked (GtkButton *button, gpointer data)
{
    on_suggestion_let_go (button, data);
    if (suggestion_was_held) {
        suggestion_was_held = FALSE;
        return;
    }
    if (suggestion_submission) {
        submission_pick_suggestion(suggestion_submission, GPOINTER_TO_UINT(data));
    }
}

/// Called from Rust. NULL empties a slot.
void
squeek_suggestions_set (const char *left, const char *middle, const char *right, uint32_t middle_bold)
{
    const char *labels[3] = { left, middle, right };
    for (int i = 0; i < 3; i++) {
        GtkWidget *b = suggestion_buttons[i];
        if (!b) {
            continue;
        }
        gtk_button_set_label (GTK_BUTTON(b), labels[i] ? labels[i] : "");
        gtk_widget_set_sensitive (b, labels[i] != NULL);
        GtkWidget *label = gtk_bin_get_child (GTK_BIN(b));
        if (GTK_IS_LABEL(label)) {
            gtk_label_set_ellipsize (GTK_LABEL(label), PANGO_ELLIPSIZE_END);
        }
    }
    if (suggestion_buttons[1]) {
        GtkStyleContext *ctx = gtk_widget_get_style_context (suggestion_buttons[1]);
        if (middle_bold) {
            gtk_style_context_add_class (ctx, "bold");
        } else {
            gtk_style_context_remove_class (ctx, "bold");
        }
    }
}

/// Called from Rust: not above the compact keyboard
static gboolean suggestions_shown = TRUE;
void
squeek_suggestions_show (uint32_t shown)
{
    suggestions_shown = shown != 0;
    if (suggestion_box) {
        gtk_widget_set_visible (suggestion_box, suggestions_shown);
    }
}

static GtkWidget *
make_suggestions (struct submission *submission, uint32_t height)
{
    static gboolean css_loaded = FALSE;
    if (!css_loaded) {
        GtkCssProvider *css = gtk_css_provider_new ();
        gtk_css_provider_load_from_data (css, SUGGESTIONS_CSS, -1, NULL);
        gtk_style_context_add_provider_for_screen (gdk_screen_get_default (),
            GTK_STYLE_PROVIDER(css), GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
        g_object_unref (css);
        css_loaded = TRUE;
    }
    suggestion_submission = submission;
    GtkWidget *box = gtk_box_new (GTK_ORIENTATION_HORIZONTAL, 0);
    gtk_widget_set_name (box, "squeek-suggestions");
    gtk_widget_set_size_request (box, -1, (gint)height);
    for (int i = 0; i < 3; i++) {
        if (i > 0) {
            gtk_box_pack_start (GTK_BOX(box), gtk_separator_new (GTK_ORIENTATION_VERTICAL), FALSE, FALSE, 0);
        }
        GtkWidget *b = gtk_button_new_with_label ("");
        gtk_widget_set_can_focus (b, FALSE);
        gtk_button_set_relief (GTK_BUTTON(b), GTK_RELIEF_NONE);
        gtk_widget_set_sensitive (b, FALSE);
        g_signal_connect (b, "pressed", G_CALLBACK(on_suggestion_pressed), GUINT_TO_POINTER(i));
        g_signal_connect (b, "released", G_CALLBACK(on_suggestion_let_go), NULL);
        g_signal_connect (b, "leave", G_CALLBACK(on_suggestion_let_go), NULL);
        g_signal_connect (b, "clicked", G_CALLBACK(on_suggestion_clicked), GUINT_TO_POINTER(i));
        g_object_set_data (G_OBJECT(b), "touch-begins", on_suggestion_pressed);
        g_object_set_data (G_OBJECT(b), "touch-ends", on_suggestion_let_go);
        g_signal_connect (b, "touch-event", G_CALLBACK(on_button_touch), GUINT_TO_POINTER(i));
        g_signal_connect (b, "unmap", G_CALLBACK(forget_touch), NULL);
        gtk_box_pack_start (GTK_BOX(box), b, TRUE, TRUE, 0);
        gtk_box_set_homogeneous (GTK_BOX(box), FALSE);
        suggestion_buttons[i] = b;
    }
    return box;
}

/* squeekboard-omamobile: the menu of a held comma key (src/comma_menu.rs says
 * when). It lies over the upper part of the keyboard, so that the keys below
 * show each change at once. Every button reads and writes the setting itself. */

/// Defined in Rust
void squeek_menu_open_settings(void);

static GtkWidget *menu_box;
static GSettings *menu_settings;

static const struct menu_button { int row; const char *label, *key, *value; } MENU[] = {
    { 0, "Short", "key-height", "short" },
    { 0, "Normal", "key-height", "normal" },
    { 0, "Tall", "key-height", "tall" },
    { 0, "Extra tall", "key-height", "extra-tall" },
    { 1, "\342\207\244 Left", "one-handed", "left" },
    { 1, "Full width", "one-handed", "off" },
    { 1, "Right \342\207\245", "one-handed", "right" },
    // (no value: a switch)
    { 2, "1 2 3 row", "number-row", NULL },
    { 2, "Swipe", "swipe-typing", NULL },
    { 2, "Settings", NULL, NULL },
    { 2, "Done", NULL, "done" },
};
static GtkWidget *menu_buttons[G_N_ELEMENTS(MENU)];

static const char MENU_CSS[] =
    "#squeek-menu { background-color: @theme_bg_color; padding: 4px; }"
    "#squeek-menu button {"
    "  background: alpha(@theme_fg_color, 0.09); border: none; box-shadow: none; text-shadow: none;"
    "  color: @theme_fg_color; padding: 0 4px; margin: 3px; min-height: 40px; min-width: 0; border-radius: 6px;"
    "}"
    "#squeek-menu button:active { background: alpha(@theme_fg_color, 0.25); }"
    "#squeek-menu button.chosen { background: @theme_selected_bg_color; color: @theme_selected_fg_color; }";

/// Called from Rust, too
void
squeek_menu_hide (void)
{
    if (menu_box) {
        gtk_widget_hide (menu_box);
    }
}

static void
menu_show_chosen (void)
{
    for (guint i = 0; i < G_N_ELEMENTS(MENU); i++) {
        gboolean on = FALSE;
        if (MENU[i].key && MENU[i].value) {
            g_autofree char *now = g_settings_get_string (menu_settings, MENU[i].key);
            on = !g_strcmp0 (now, MENU[i].value);
        } else if (MENU[i].key) {
            on = g_settings_get_boolean (menu_settings, MENU[i].key);
        }
        GtkStyleContext *ctx = gtk_widget_get_style_context (menu_buttons[i]);
        if (on) {
            gtk_style_context_add_class (ctx, "chosen");
        } else {
            gtk_style_context_remove_class (ctx, "chosen");
        }
    }
}

/// Called from Rust
void
squeek_menu_show (void)
{
    if (menu_box) {
        menu_show_chosen ();
        gtk_widget_show (menu_box);
    }
}

static void
on_menu_clicked (GtkButton *button, gpointer data)
{
    (void)button;
    const struct menu_button *b = &MENU[GPOINTER_TO_UINT(data)];
    if (b->key && b->value) {
        g_settings_set_string (menu_settings, b->key, b->value);
    } else if (b->key) {
        g_settings_set_boolean (menu_settings, b->key, !g_settings_get_boolean (menu_settings, b->key));
    } else {
        squeek_menu_hide ();
        if (!b->value) {
            squeek_menu_open_settings ();
        }
        return;
    }
    menu_show_chosen ();
}

/// NULL with an older schema
static GtkWidget *
make_menu (void)
{
    GSettingsSchemaSource *schemas = g_settings_schema_source_get_default ();
    g_autoptr (GSettingsSchema) schema = schemas ? g_settings_schema_source_lookup (schemas, "sm.puri.Squeekboard", TRUE) : NULL;
    if (!schema) {
        return NULL;
    }
    for (guint i = 0; i < G_N_ELEMENTS(MENU); i++) {
        if (MENU[i].key && !g_settings_schema_has_key (schema, MENU[i].key)) {
            return NULL;
        }
    }
    if (!menu_settings) {
        menu_settings = g_settings_new ("sm.puri.Squeekboard");
        GtkCssProvider *css = gtk_css_provider_new ();
        gtk_css_provider_load_from_data (css, MENU_CSS, -1, NULL);
        gtk_style_context_add_provider_for_screen (gdk_screen_get_default (),
            GTK_STYLE_PROVIDER(css), GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
        g_object_unref (css);
    }
    GtkWidget *rows[3];
    GtkWidget *column = gtk_box_new (GTK_ORIENTATION_VERTICAL, 0);
    for (int i = 0; i < 3; i++) {
        rows[i] = gtk_box_new (GTK_ORIENTATION_HORIZONTAL, 0);
        gtk_box_set_homogeneous (GTK_BOX(rows[i]), TRUE);
        gtk_box_pack_start (GTK_BOX(column), rows[i], FALSE, FALSE, 0);
    }
    for (guint i = 0; i < G_N_ELEMENTS(MENU); i++) {
        GtkWidget *b = gtk_button_new_with_label (MENU[i].label);
        gtk_widget_set_can_focus (b, FALSE);
        g_signal_connect (b, "clicked", G_CALLBACK(on_menu_clicked), GUINT_TO_POINTER(i));
        g_signal_connect (b, "touch-event", G_CALLBACK(on_button_touch), NULL);
        g_signal_connect (b, "unmap", G_CALLBACK(forget_touch), NULL);
        gtk_box_pack_start (GTK_BOX(rows[MENU[i].row]), b, TRUE, TRUE, 0);
        menu_buttons[i] = b;
    }
    // (with a window of its own: a tap between two buttons is no key)
    GtkWidget *box = gtk_event_box_new ();
    gtk_widget_set_name (box, "squeek-menu");
    gtk_container_add (GTK_CONTAINER(box), column);
    gtk_widget_set_valign (box, GTK_ALIGN_START);
    gtk_widget_show_all (column);
    gtk_widget_set_no_show_all (box, TRUE);
    return box;
}

/// The letter being pressed goes over the keys and the strip, so it is drawn
/// after both
static gboolean
draw_popup (GtkWidget *box, cairo_t *cr, gpointer keyboard)
{
    GtkAllocation outer, keys;
    gtk_widget_get_allocation (box, &outer);
    gtk_widget_get_allocation (GTK_WIDGET(keyboard), &keys);
    cairo_save (cr);
    cairo_translate (cr, keys.x - outer.x, keys.y - outer.y);
    eek_gtk_keyboard_draw_popup (EEK_GTK_KEYBOARD(keyboard), cr, keys.y - outer.y);
    cairo_restore (cr);
    return FALSE;
}

static void
make_widget (struct panel_manager *self)
{
    if (self->widget) {
        g_error("Widget already present");
    }
    watch_fingers ();
    self->widget = eek_gtk_keyboard_new (self->state, self->submission, self->state_manager, self->popover);

    gtk_widget_set_has_tooltip (self->widget, TRUE);
    uint32_t strip = squeek_suggestions_strip_height ();
    GtkWidget *vbox = gtk_box_new (GTK_ORIENTATION_VERTICAL, 0);
    if (strip > 0) {
        suggestion_box = make_suggestions (self->submission, strip);
        gtk_box_pack_start (GTK_BOX(vbox), suggestion_box, FALSE, FALSE, 0);
    }
    gtk_box_pack_start (GTK_BOX(vbox), self->widget, TRUE, TRUE, 0);
    g_signal_connect_after (vbox, "draw", G_CALLBACK(draw_popup), self->widget);
    GtkWidget *overlay = gtk_overlay_new ();
    gtk_container_add (GTK_CONTAINER(overlay), vbox);
    menu_box = make_menu ();
    if (menu_box) {
        gtk_overlay_add_overlay (GTK_OVERLAY(overlay), menu_box);
    }
    gtk_container_add (GTK_CONTAINER(self->window), overlay);
    gtk_widget_show_all (overlay);
    squeek_suggestions_show (suggestions_shown);
}


// Called also from rust
/// Updates the size
void
panel_manager_resize (struct panel_manager *self, uint32_t height)
{
    phosh_layer_surface_set_size(self->window, 0, height);
    phosh_layer_surface_set_exclusive_zone(self->window, height);
    phosh_layer_surface_wl_surface_commit(self->window);
}

// Called from rust
/// Creates a new panel widget
void
panel_manager_request_widget (struct panel_manager *self, struct wl_output *output, uint32_t height, struct squeek_panel_manager *mgr)
{
    if (!self->window) {
        self->window = g_object_new (
            PHOSH_TYPE_LAYER_SURFACE,
            "layer-shell", squeek_wayland->layer_shell,
            "wl-output", output,
            "height", height,
            "anchor", ZWLR_LAYER_SURFACE_V1_ANCHOR_BOTTOM
            | ZWLR_LAYER_SURFACE_V1_ANCHOR_LEFT
            | ZWLR_LAYER_SURFACE_V1_ANCHOR_RIGHT,
            "layer", ZWLR_LAYER_SHELL_V1_LAYER_TOP,
            "kbd-interactivity", FALSE,
            "exclusive-zone", height,
            "namespace", "osk",
            NULL
        );
        g_object_connect (self->window,
            "swapped-signal::destroy", G_CALLBACK(on_destroy), self,
            "swapped-signal::configured", G_CALLBACK(on_surface_configure), mgr,
            NULL);
        // The properties below are just to make hacking easier.
        // The way we use layer-shell overrides some,
        // and there's no space in the protocol for others.
        // Those may still be useful in the future,
        // or for hacks with regular windows.
        gtk_widget_set_can_focus (GTK_WIDGET(self->window), FALSE);
        g_object_set (G_OBJECT(self->window), "accept_focus", FALSE, NULL);
        gtk_window_set_title (GTK_WINDOW(self->window), "Squeekboard");
        gtk_window_set_icon_name (GTK_WINDOW(self->window), "squeekboard");
        gtk_window_set_keep_above (GTK_WINDOW(self->window), TRUE);
    } else {
        panel_manager_resize(self, height);
    }

    if (!self->widget) {
        make_widget(self);
    }

    gtk_widget_show (GTK_WIDGET(self->window));
}

struct panel_manager panel_manager_new(EekboardContextService *state, struct submission *submission, struct squeek_state_manager *state_manager, struct squeek_popover *popover)
{
    struct panel_manager mgr = {
        .state = state,
        .submission = submission,
        .window = NULL,
        .widget = NULL,
        .current_output = NULL,
        .state_manager = state_manager,
        .popover = popover,
    };
    return mgr;
}
