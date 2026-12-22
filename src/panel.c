#include "eekboard/eekboard-context-service.h"
#include "wayland.h"
#include "panel.h"


// Called from rust
/// Destroys the widget
void
panel_manager_hide(struct panel_manager *self)
{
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

static GtkWidget *suggestion_buttons[3];
static GtkWidget *suggestion_box;
static gboolean suggestions_visible = TRUE;
static struct submission *suggestion_submission;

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

static void
on_suggestion_clicked (GtkButton *button, gpointer data)
{
    (void)button;
    if (suggestion_submission) {
        submission_pick_suggestion(suggestion_submission, GPOINTER_TO_UINT(data));
    }
}

/// Called from Rust: no strip on a password field, where it stays empty.
/// The panel's height comes from state.rs.
void
squeek_suggestions_show (uint32_t visible)
{
    suggestions_visible = visible != 0;
    if (suggestion_box) {
        gtk_widget_set_visible (suggestion_box, suggestions_visible);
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
        g_signal_connect (b, "clicked", G_CALLBACK(on_suggestion_clicked), GUINT_TO_POINTER(i));
        gtk_box_pack_start (GTK_BOX(box), b, TRUE, TRUE, 0);
        gtk_box_set_homogeneous (GTK_BOX(box), FALSE);
        suggestion_buttons[i] = b;
    }
    suggestion_box = box;
    // cleared by GTK when the panel is destroyed
    g_object_add_weak_pointer (G_OBJECT(box), (gpointer *)&suggestion_box);
    return box;
}

static void
make_widget (struct panel_manager *self)
{
    if (self->widget) {
        g_error("Widget already present");
    }
    self->widget = eek_gtk_keyboard_new (self->state, self->submission, self->state_manager, self->popover);

    gtk_widget_set_has_tooltip (self->widget, TRUE);
    uint32_t strip = squeek_suggestions_strip_height ();
    if (strip > 0) {
        GtkWidget *vbox = gtk_box_new (GTK_ORIENTATION_VERTICAL, 0);
        gtk_box_pack_start (GTK_BOX(vbox), make_suggestions (self->submission, strip), FALSE, FALSE, 0);
        gtk_box_pack_start (GTK_BOX(vbox), self->widget, TRUE, TRUE, 0);
        gtk_container_add (GTK_CONTAINER(self->window), vbox);
        gtk_widget_show_all (vbox);
        gtk_widget_set_visible (suggestion_box, suggestions_visible);
    } else {
        gtk_container_add (GTK_CONTAINER(self->window), self->widget);
        gtk_widget_show_all(self->widget);
    }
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
