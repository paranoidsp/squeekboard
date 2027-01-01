/*
 * Copyright (C) 2010-2011 Daiki Ueno <ueno@unixuser.org>
 * Copyright (C) 2010-2011 Red Hat, Inc.
 *
 * This library is free software; you can redistribute it and/or
 * modify it under the terms of the GNU Lesser General Public License
 * as published by the Free Software Foundation; either version 2 of
 * the License, or (at your option) any later version.
 *
 * This library is distributed in the hope that it will be useful, but
 * WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
 * Lesser General Public License for more details.
 *
 * You should have received a copy of the GNU Lesser General Public
 * License along with this library; if not, write to the Free Software
 * Foundation, Inc., 51 Franklin Street, Fifth Floor, Boston, MA
 * 02110-1301 USA
 */

/**
 * SECTION:eek-gtk-keyboard
 * @short_description: a #GtkWidget displaying #EekKeyboard
 */

#include "config.h"

#include <math.h>
#include <string.h>

#include "eek-renderer.h"
#include "eek-keyboard.h"

#include "eek-gtk-keyboard.h"

#include "eekboard/eekboard-context-service.h"
#include "src/layout.h"
#include "src/popover.h"
#include "src/submission.h"

#define LIBFEEDBACK_USE_UNSTABLE_API
#include <libfeedback.h>

#define SQUEEKBOARD_APP_ID "sm.puri.squeekboard"

/// How long the line stays behind the finger
#define TRAIL_US (350 * 1000)
#define TRAIL_WIDTH 7.0
/// More than a finger makes in TRAIL_US (240 events a second)
#define TRAIL_POINTS 128

/// A key held for a symbol while the next one goes down: long after the symbol
/// showed up (420 ms), that finger is not there any more
#define FINGER_GONE_US (1000 * 1000)

typedef struct _EekGtkKeyboardPrivate
{
    EekRenderer *renderer; // owned, nullable
    struct render_geometry render_geometry; // mutable

    EekboardContextService *eekboard_context; // unowned reference
    struct squeek_popover *popover; // shared reference
    struct squeek_state_manager *state_manager; // shared reference
    struct submission *submission; // unowned reference

    Layout *keyboard; // unowned reference; it's kept in server-context

    GdkEventSequence *sequence; // unowned reference
    gint64 sequence_since; // when it came down, monotonic, us
    LfbEvent *event;

    gulong kb_signal;
    GSettings *settings; // owned, nullable

    /// The line behind a finger that draws a word
    struct trail {
        struct { double x, y; gint64 at; } points[TRAIL_POINTS]; // a ring
        guint first, count;
        guint tick; // 0: nothing to show
        GdkRectangle drawn; // where the last frame had it
        double colour[3];
        cairo_surface_t *keys; // the keyboard under it, owned, nullable
    } trail;
} EekGtkKeyboardPrivate;

G_DEFINE_TYPE_WITH_PRIVATE (EekGtkKeyboard, eek_gtk_keyboard, GTK_TYPE_DRAWING_AREA)

static void
eek_gtk_keyboard_real_realize (GtkWidget      *self)
{
    gtk_widget_set_events (self,
                           GDK_EXPOSURE_MASK |
                           GDK_KEY_PRESS_MASK |
                           GDK_KEY_RELEASE_MASK |
                           GDK_BUTTON_PRESS_MASK |
                           GDK_BUTTON_RELEASE_MASK |
                           GDK_BUTTON_MOTION_MASK |
                           GDK_TOUCH_MASK);

    GTK_WIDGET_CLASS (eek_gtk_keyboard_parent_class)->realize (self);
}

static void set_allocation_size(EekGtkKeyboard *gtk_keyboard,
    struct squeek_layout *layout, gdouble width, gdouble height)
{
    // This is where size-dependent surfaces would be released
    EekGtkKeyboardPrivate *priv =
        eek_gtk_keyboard_get_instance_private (gtk_keyboard);
    priv->render_geometry = eek_render_geometry_from_allocation_size(
        layout, width, height);
}

/// The area the line covers now
static GdkRectangle
trail_area (struct trail *t)
{
    GdkRectangle r = { 0, 0, 0, 0 };
    for (guint i = 0; i < t->count; i++) {
        guint n = (t->first + i) % TRAIL_POINTS;
        GdkRectangle p = {
            floor (t->points[n].x - TRAIL_WIDTH), floor (t->points[n].y - TRAIL_WIDTH),
            2 * TRAIL_WIDTH + 2, 2 * TRAIL_WIDTH + 2,
        };
        if (i == 0) { r = p; } else { gdk_rectangle_union (&r, &p, &r); }
    }
    return r;
}

static void
trail_forget (GtkWidget *self, struct trail *t)
{
    if (t->tick) {
        gtk_widget_remove_tick_callback (self, t->tick);
        t->tick = 0;
    }
    t->count = 0;
    t->drawn = (GdkRectangle){ 0, 0, 0, 0 };
    g_clear_pointer (&t->keys, cairo_surface_destroy);
}

/// Once per frame, however many events the finger made: only the part of the
/// keyboard under the line is drawn again.
static gboolean
trail_tick (GtkWidget *self, GdkFrameClock *clock, gpointer data)
{
    (void)clock; (void)data;
    EekGtkKeyboardPrivate *priv =
        eek_gtk_keyboard_get_instance_private (EEK_GTK_KEYBOARD (self));
    struct trail *t = &priv->trail;
    gint64 now = g_get_monotonic_time ();
    while (t->count && now - t->points[t->first].at > TRAIL_US) {
        t->first = (t->first + 1) % TRAIL_POINTS;
        t->count--;
    }
    GdkRectangle area = trail_area (t), both = area;
    if (t->drawn.width) {
        if (area.width) { gdk_rectangle_union (&area, &t->drawn, &both); } else { both = t->drawn; }
    }
    if (both.width) {
        gtk_widget_queue_draw_area (self, both.x, both.y, both.width, both.height);
    }
    t->drawn = area;
    if (t->count) {
        return G_SOURCE_CONTINUE;
    }
    t->tick = 0;
    g_clear_pointer (&t->keys, cairo_surface_destroy);
    return G_SOURCE_REMOVE;
}

static void
trail_add (GtkWidget *self, struct trail *t, double x, double y)
{
    if (!t->tick) {
        t->first = t->count = 0;
        squeek_trail_colour (t->colour);
        t->tick = gtk_widget_add_tick_callback (self, trail_tick, NULL, NULL);
    }
    if (t->count == TRAIL_POINTS) {
        t->first = (t->first + 1) % TRAIL_POINTS;
        t->count--;
    }
    guint n = (t->first + t->count++) % TRAIL_POINTS;
    t->points[n].x = x;
    t->points[n].y = y;
    t->points[n].at = g_get_monotonic_time ();
}

static void
trail_draw (cairo_t *cr, struct trail *t)
{
    gint64 now = g_get_monotonic_time ();
    cairo_save (cr);
    // (flat ends would leave gaps in a bend, round ones dots where two overlap:
    // each piece takes the place of what is under it)
    cairo_push_group (cr);
    cairo_set_operator (cr, CAIRO_OPERATOR_SOURCE);
    cairo_set_line_cap (cr, CAIRO_LINE_CAP_ROUND);
    for (guint i = 1; i < t->count; i++) {
        guint a = (t->first + i - 1) % TRAIL_POINTS, b = (t->first + i) % TRAIL_POINTS;
        double left = 1.0 - (double)(now - t->points[b].at) / TRAIL_US;
        if (left <= 0.0) { continue; }
        cairo_set_source_rgba (cr, t->colour[0], t->colour[1], t->colour[2], 0.8 * left);
        cairo_set_line_width (cr, TRAIL_WIDTH * (0.4 + 0.6 * left));
        cairo_move_to (cr, t->points[a].x, t->points[a].y);
        cairo_line_to (cr, t->points[b].x, t->points[b].y);
        cairo_stroke (cr);
    }
    cairo_pop_group_to_source (cr);
    cairo_paint (cr);
    cairo_restore (cr);
}

/// The keyboard with the line on it. The keys are drawn once, and again when
/// anything but the line changes (all of the keyboard is then to be drawn).
static void
draw_with_trail (GtkWidget *self, cairo_t *cr, EekGtkKeyboardPrivate *priv, GtkAllocation *size)
{
    struct trail *t = &priv->trail;
    GdkRectangle clip;
    gboolean all = !gdk_cairo_get_clip_rectangle (cr, &clip)
        || (clip.width >= size->width && clip.height >= size->height);
    if (all) {
        g_clear_pointer (&t->keys, cairo_surface_destroy);
    }
    if (!t->keys) {
        t->keys = gdk_window_create_similar_surface (gtk_widget_get_window (self),
            CAIRO_CONTENT_COLOR_ALPHA, size->width, size->height);
        cairo_t *k = cairo_create (t->keys);
        eek_renderer_render_keyboard (priv->renderer, priv->render_geometry,
            priv->submission, k, priv->keyboard);
        cairo_destroy (k);
    }
    cairo_set_source_surface (cr, t->keys, 0, 0);
    cairo_paint (cr);
    trail_draw (cr, t);
}

static gboolean
eek_gtk_keyboard_real_draw (GtkWidget *self,
                            cairo_t   *cr)
{
    EekGtkKeyboard *keyboard = EEK_GTK_KEYBOARD (self);
    EekGtkKeyboardPrivate *priv =
        eek_gtk_keyboard_get_instance_private (keyboard);
    GtkAllocation allocation;
    gtk_widget_get_allocation (self, &allocation);

    if (!priv->keyboard) {
        return FALSE;
    }

    if (!priv->renderer) {
        PangoContext *pcontext = gtk_widget_get_pango_context (self);

        priv->renderer = eek_renderer_new (
                    priv->keyboard,
                    pcontext);

        set_allocation_size (keyboard, priv->keyboard->layout,
            allocation.width, allocation.height);
        eek_renderer_set_scale_factor (priv->renderer,
                                       gtk_widget_get_scale_factor (self));
    }

    if (priv->trail.tick) {
        draw_with_trail (self, cr, priv, &allocation);
        return FALSE;
    }

    eek_renderer_render_keyboard (priv->renderer, priv->render_geometry,
        priv->submission, cr, priv->keyboard);
    return FALSE;
}

void
eek_gtk_keyboard_draw_popup (EekGtkKeyboard *keyboard, cairo_t *cr, double above)
{
    EekGtkKeyboardPrivate *priv =
        eek_gtk_keyboard_get_instance_private (keyboard);
    if (!priv->keyboard || !priv->renderer) {
        return;
    }
    struct transformation t = priv->render_geometry.widget_to_layout;
    cairo_save (cr);
    cairo_translate (cr, t.origin_x, t.origin_y);
    cairo_scale (cr, t.scale_x, t.scale_y);
    squeek_layout_draw_popup (priv->keyboard->layout, priv->renderer, cr, priv->submission,
        -(above + t.origin_y) / t.scale_y);
    cairo_restore (cr);
}

static void
eek_gtk_keyboard_real_size_allocate (GtkWidget     *self,
                                     GtkAllocation *allocation)
{
    EekGtkKeyboard *keyboard = EEK_GTK_KEYBOARD (self);
    EekGtkKeyboardPrivate *priv =
        eek_gtk_keyboard_get_instance_private (keyboard);

    if (priv->renderer) {
        set_allocation_size (keyboard, priv->keyboard->layout,
            allocation->width, allocation->height);
    }

    trail_forget (self, &priv->trail);

    GTK_WIDGET_CLASS (eek_gtk_keyboard_parent_class)->
        size_allocate (self, allocation);
}

static void
on_event_triggered (LfbEvent      *event,
                    GAsyncResult  *res,
                    gpointer      unused)
{
    (void)unused;
    g_autoptr (GError) err = NULL;

    if (!lfb_event_trigger_feedback_finish (event, res, &err)) {
        g_warning ("Failed to trigger feedback for '%s': %s",
                   lfb_event_get_event (event), err->message);
    }
}

static void depress(EekGtkKeyboard *self,
                    gdouble x, gdouble y, guint32 time)
{
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (self);
    if (!priv->keyboard) {
        return;
    }
    squeek_layout_depress(priv->keyboard->layout,
                          priv->submission,
                          x, y, priv->render_geometry.widget_to_layout, time, self);
}

static void drag(EekGtkKeyboard *self,
                 gdouble x, gdouble y, guint32 time)
{
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (self);
    if (!priv->keyboard) {
        return;
    }
    squeek_layout_drag(eekboard_context_service_get_keyboard(priv->eekboard_context)->layout,
                       priv->submission,
                       x, y, priv->render_geometry.widget_to_layout, time,
                       priv->popover, priv->state_manager, self);
    if (squeek_layout_is_swiping(eekboard_context_service_get_keyboard(priv->eekboard_context)->layout)) {
        trail_add(GTK_WIDGET(self), &priv->trail, x, y);
    }
}

static void release(EekGtkKeyboard *self, guint32 time)
{
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (self);
    if (!priv->keyboard) {
        return;
    }
    squeek_layout_release(eekboard_context_service_get_keyboard(priv->eekboard_context)->layout,
                          priv->submission, priv->render_geometry.widget_to_layout, time,
                          priv->popover, priv->state_manager, self);
}

/// A swipe that ends any other way than by lifting its finger types nothing
static void drop_swipe(EekGtkKeyboard *self)
{
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (self);
    if (priv->keyboard) {
        squeek_layout_drop_swipe(eekboard_context_service_get_keyboard(priv->eekboard_context)->layout);
    }
}

static gboolean
eek_gtk_keyboard_real_button_press_event (GtkWidget      *self,
                                          GdkEventButton *event)
{
    if (event->type == GDK_BUTTON_PRESS && event->button == 1) {
        depress(EEK_GTK_KEYBOARD(self), event->x, event->y, event->time);
    }
    return TRUE;
}

// TODO: this belongs more in gtk_keyboard, with a way to find out which key to re-render
static gboolean
eek_gtk_keyboard_real_button_release_event (GtkWidget      *self,
                                            GdkEventButton *event)
{
    if (event->type == GDK_BUTTON_RELEASE && event->button == 1) {
        // TODO: can the event have different coords than the previous move event?
        release(EEK_GTK_KEYBOARD(self), event->time);
    }
    return TRUE;
}

static gboolean
eek_gtk_keyboard_leave_event (GtkWidget      *self,
                              GdkEventCrossing *event)
{
    if (event->type == GDK_LEAVE_NOTIFY) {
        // TODO: can the event have different coords than the previous move event?
        release(EEK_GTK_KEYBOARD(self), event->time);
    }
    return TRUE;
}


static gboolean
eek_gtk_keyboard_real_motion_notify_event (GtkWidget      *self,
                                           GdkEventMotion *event)
{
    if (event->state & GDK_BUTTON1_MASK) {
        drag(EEK_GTK_KEYBOARD(self), event->x, event->y, event->time);
    }
    return TRUE;
}

// Only one touch stream at a time allowed. Others will be completely ignored.
static gboolean
handle_touch_event (GtkWidget     *widget,
                    GdkEventTouch *event)
{
    EekGtkKeyboard        *self = EEK_GTK_KEYBOARD (widget);
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (self);

    /* For each new touch, release the previous one and record the new event
       sequence. */
    if (event->type == GDK_TOUCH_BEGIN) {
        drop_swipe(self);
        // A finger that comes down twice has lifted in between, and the
        // compositor told somebody else. So has, most likely, one that is
        // "down" for this long while the next finger types.
        gint64 now = g_get_monotonic_time ();
        if (priv->sequence && (priv->sequence == event->sequence
                || now - priv->sequence_since > FINGER_GONE_US)) {
            squeek_layout_finger_gone (priv->submission);
        }
        release(self, event->time);
        priv->sequence = event->sequence;
        priv->sequence_since = now;
        depress(self, event->x, event->y, event->time);
        return TRUE;
    }

    /* Only allow the latest touch point to be dragged. */
    if (event->type == GDK_TOUCH_UPDATE && event->sequence == priv->sequence) {
        drag(self, event->x, event->y, event->time);
    }
    else if (event->type == GDK_TOUCH_END || event->type == GDK_TOUCH_CANCEL) {
        // TODO: can the event have different coords than the previous update event?
        /* Only respond to the release of the latest touch point. Previous
           touches have already been released. */
        if (event->sequence == priv->sequence) {
            if (event->type == GDK_TOUCH_CANCEL) {
                drop_swipe(self);
                if (priv->keyboard) {
                    squeek_layout_touch_cancelled (eekboard_context_service_get_keyboard(priv->eekboard_context)->layout, priv->submission);
                }
            }
            release(self, event->time);
            priv->sequence = NULL;
        }
    }
    return TRUE;
}

static void
eek_gtk_keyboard_real_unmap (GtkWidget *self)
{
    EekGtkKeyboardPrivate *priv =
        eek_gtk_keyboard_get_instance_private (EEK_GTK_KEYBOARD (self));

    trail_forget (self, &priv->trail);
    if (priv->keyboard) {
        squeek_layout_release_all_only(
            priv->keyboard->layout,
            priv->submission,
            gdk_event_get_time(NULL));
    }

    GTK_WIDGET_CLASS (eek_gtk_keyboard_parent_class)->unmap (self);
}

static void
eek_gtk_keyboard_set_property (GObject      *object,
                               guint         prop_id,
                               const GValue *value,
                               GParamSpec   *pspec)
{
    (void)value;
    switch (prop_id) {
    default:
        G_OBJECT_WARN_INVALID_PROPERTY_ID (object, prop_id, pspec);
        break;
    }
}

// This may actually get called multiple times in a row
// if both a parent object and its parent get destroyed
static void
eek_gtk_keyboard_dispose (GObject *object)
{
    EekGtkKeyboard        *self = EEK_GTK_KEYBOARD (object);
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (self);

    if (priv->kb_signal != 0) {
        g_signal_handler_disconnect(priv->eekboard_context, priv->kb_signal);
        priv->kb_signal = 0;
    }

    g_clear_object (&priv->settings);
    trail_forget (GTK_WIDGET (self), &priv->trail);

    if (priv->renderer) {
        eek_renderer_free(priv->renderer);
        priv->renderer = NULL;
    }

    if (priv->keyboard) {
        squeek_layout_release_all_only(
            priv->keyboard->layout,
            priv->submission,
            gdk_event_get_time(NULL));
        priv->keyboard = NULL;
    }

    if (priv->event) {
        g_clear_object (&priv->event);
        lfb_uninit ();
    }

    G_OBJECT_CLASS (eek_gtk_keyboard_parent_class)->dispose (object);
}

static void
eek_gtk_keyboard_class_init (EekGtkKeyboardClass *klass)
{
    GtkWidgetClass *widget_class = GTK_WIDGET_CLASS (klass);
    GObjectClass *gobject_class = G_OBJECT_CLASS (klass);

    widget_class->realize = eek_gtk_keyboard_real_realize;
    widget_class->unmap = eek_gtk_keyboard_real_unmap;
    widget_class->draw = eek_gtk_keyboard_real_draw;
    widget_class->size_allocate = eek_gtk_keyboard_real_size_allocate;
    widget_class->button_press_event =
        eek_gtk_keyboard_real_button_press_event;
    widget_class->button_release_event =
        eek_gtk_keyboard_real_button_release_event;
    widget_class->motion_notify_event =
        eek_gtk_keyboard_real_motion_notify_event;
    widget_class->leave_notify_event =
        eek_gtk_keyboard_leave_event;

    widget_class->touch_event = handle_touch_event;

    gobject_class->set_property = eek_gtk_keyboard_set_property;
    gobject_class->dispose = eek_gtk_keyboard_dispose;
}

static void
eek_gtk_keyboard_init (EekGtkKeyboard *self)
{
    EekGtkKeyboardPrivate *priv = eek_gtk_keyboard_get_instance_private (EEK_GTK_KEYBOARD (self));
    g_autoptr(GError) err = NULL;

    if (lfb_init(SQUEEKBOARD_APP_ID, &err)) {
        priv->event = lfb_event_new ("button-pressed");
    } else {
        g_warning ("Failed to init libfeedback: %s", err->message);
    }

    GtkIconTheme *theme = gtk_icon_theme_get_default ();

    gtk_icon_theme_add_resource_path (theme, "/sm/puri/squeekboard/icons");
}

static void
on_notify_keyboard (GObject              *object,
                    GParamSpec           *spec,
                    EekGtkKeyboard *self) {
    (void)spec;
    EekGtkKeyboardPrivate *priv = (EekGtkKeyboardPrivate*)eek_gtk_keyboard_get_instance_private (self);
    priv->keyboard = eekboard_context_service_get_keyboard(EEKBOARD_CONTEXT_SERVICE(object));
    if (priv->renderer) {
        eek_renderer_free(priv->renderer);
    }
    priv->renderer = NULL;
    trail_forget (GTK_WIDGET (self), &priv->trail);
    gtk_widget_queue_draw(GTK_WIDGET(self));
}

/**
 * Create a new #GtkWidget displaying @keyboard.
 * Returns: a #GtkWidget
 */
GtkWidget *
eek_gtk_keyboard_new (EekboardContextService *eekservice,
                      struct submission *submission,
                      struct squeek_state_manager *state_manager,
                      struct squeek_popover *popover)
{
    EekGtkKeyboard *ret = EEK_GTK_KEYBOARD(g_object_new (EEK_TYPE_GTK_KEYBOARD, NULL));
    EekGtkKeyboardPrivate *priv = (EekGtkKeyboardPrivate*)eek_gtk_keyboard_get_instance_private (ret);
    priv->popover = popover;
    priv->eekboard_context = eekservice;
    priv->submission = submission;
    priv->state_manager = state_manager;
    priv->renderer = NULL;
    // This should really be done on initialization.
    // Before the widget is allocated,
    // we don't really know what geometry it takes.
    // When it's off the screen, we also kinda don't.
    struct render_geometry initial_geometry = {
        // Set to 100 just to make sure if there's any attempt to use it,
        // it actually gives plausible results instead of blowing up,
        // e.g. on zero division.
        .allocation_width = 100,
        .allocation_height = 100,
        .widget_to_layout = {
            .origin_x = 0,
            .origin_y = 0,
            .scale_x = 1,
            .scale_y = 1,
        },
    };
    priv->render_geometry = initial_geometry;

    priv->kb_signal = g_signal_connect (eekservice,
                      "notify::keyboard",
                      G_CALLBACK(on_notify_keyboard),
                      ret);
    on_notify_keyboard(G_OBJECT(eekservice), NULL, ret);
    // (an older schema has no such key)
    GSettingsSchemaSource *schemas = g_settings_schema_source_get_default ();
    g_autoptr (GSettingsSchema) schema = schemas ? g_settings_schema_source_lookup (schemas, "sm.puri.Squeekboard", TRUE) : NULL;
    if (schema && g_settings_schema_has_key (schema, "one-handed")) {
        priv->settings = g_settings_new ("sm.puri.Squeekboard");
        g_signal_connect_object (priv->settings, "changed::one-handed", G_CALLBACK(gtk_widget_queue_resize), ret, G_CONNECT_SWAPPED);
        // (it tells of changes only once it was read)
        g_free (g_settings_get_string (priv->settings, "one-handed"));
    }
    /* TODO: this is how a compound keyboard
     * made out of a layout and a suggestion bar could start.
     * GtkBox *box = GTK_BOX(gtk_box_new(GTK_ORIENTATION_VERTICAL, 0));
    GtkEntry *fill = GTK_ENTRY(gtk_entry_new());
    gtk_box_pack_start(box, GTK_WIDGET(fill), FALSE, FALSE, 0);
    gtk_box_pack_start(box, GTK_WIDGET(ret), TRUE, TRUE, 0);
    return GTK_WIDGET(box);*/
    return GTK_WIDGET(ret);
}

/**
 * eek_gtk_keyboard_emit_feedback:
 *
 * Emit button press haptic feedback via libfeedack.
 */
void
eek_gtk_keyboard_emit_feedback (EekGtkKeyboard *self)
{
    EekGtkKeyboardPrivate *priv;

    g_return_if_fail (EEK_IS_GTK_KEYBOARD (self));

    priv = eek_gtk_keyboard_get_instance_private (EEK_GTK_KEYBOARD (self));
    if (priv->event) {
        lfb_event_trigger_feedback_async (priv->event,
                                          NULL,
                                          (GAsyncReadyCallback)on_event_triggered,
                                          NULL);
    }
}
