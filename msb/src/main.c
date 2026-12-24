#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "hardware/gpio.h"
#include "pico/rand.h"
#include "pico/stdlib.h"
#include "tusb.h"

#include "keymap.h"
#include "quotes.h"

// Button wiring: each switch connects the GPIO to GND. The internal pull-up is
// enabled, so a released button reads high and a pressed button reads low.
#define PIN_BUTTON_QUOTE_1 2
#define PIN_BUTTON_QUOTE_2 3
#define PIN_BUTTON_CTRL_C 4

#define BUTTON_COUNT 3

// Pending presses kept in the FIFO: at most this many queued inputs, counting
// all three buttons together.
#define EVENT_QUEUE_SIZE 10

// Contact-bounce filter: a switch must hold its new state for this long before
// the change is accepted. This applies to both the press and the release, so a
// tap shorter than this many milliseconds is ignored. Keep it small: at 250 ms
// an ordinary quick tap never registers at all.
#define DEBOUNCE_MS 20

// Dead time for one button after a press is accepted. 0 accepts every
// bounce-free press no matter how fast the same button is tapped again; raise
// it (250 was the earlier setting) to treat a fast re-press as one press.
#define REPEAT_MS 0

// Keyboard timing. USB polling is every 1 ms; these times leave the host ample
// opportunity to see both the key-down and key-up reports.
#define KEY_HOLD_MS 8
#define KEY_GAP_MS 8

enum {
    EVENT_QUOTE_1 = 0,
    EVENT_QUOTE_2,
    EVENT_CTRL_C,
};

typedef struct {
    uint8_t pin;
    bool raw_pressed;       // last instantaneous reading
    bool stable_pressed;    // debounced reading
    absolute_time_t raw_changed_at;
    absolute_time_t repeat_ready_at; // no new press accepted before this
} button_t;

static button_t buttons[BUTTON_COUNT] = {
    {.pin = PIN_BUTTON_QUOTE_1},
    {.pin = PIN_BUTTON_QUOTE_2},
    {.pin = PIN_BUTTON_CTRL_C},
};

// Accepted presses are queued so presses made while a quote is still being
// typed each run once afterwards. SW3 is an override: pressing it discards any
// queued quote presses and cancels a quote that is already being typed.
static uint8_t event_queue[EVENT_QUEUE_SIZE];
static uint8_t queue_head;
static uint8_t queue_tail;
static uint8_t queue_count;

typedef struct {
    const char *const *items;
    size_t count;
    size_t last;
    bool has_last;
} quote_list_t;

static quote_list_t quote_lists[2] = {
    {quotes_button_1, QUOTES_BUTTON_1_COUNT, 0, false},
    {quotes_button_2, QUOTES_BUTTON_2_COUNT, 0, false},
};

typedef enum {
    ACTION_NONE = 0,
    ACTION_QUOTE,
    ACTION_CTRL_C,
    ACTION_ENTER,
} action_kind_t;

typedef enum {
    PHASE_PRESS = 0,
    PHASE_RELEASE,
} action_phase_t;

static action_kind_t action_kind = ACTION_NONE;
static action_phase_t action_phase = PHASE_PRESS;

// Set when a quote finishes while more presses are still queued. Enter is held
// back so every queued quote lands before it, then sent once the queue is
// empty. This is what makes two buttons pressed at the same time type both
// quotes and then a single Enter.
static bool enter_pending;

// Typed after a quote when the next queued press is another quote, so two
// queued messages are separated instead of running into each other.
static const char QUOTE_SEPARATOR[] = " ";

// True while an ACTION_QUOTE is typing that separator rather than a quote.
static bool action_separator;
static const char *action_text;
static size_t action_text_len;
static size_t action_text_pos;
static absolute_time_t action_due;

static void init_buttons(void) {
    for (size_t i = 0; i < BUTTON_COUNT; i++) {
        button_t *b = &buttons[i];
        gpio_init(b->pin);
        gpio_set_dir(b->pin, GPIO_IN);
        gpio_pull_up(b->pin);

        // Start from the observed state. A button held during reset therefore
        // does nothing until it has been released and pressed again.
        b->raw_pressed = !gpio_get(b->pin);
        b->stable_pressed = b->raw_pressed;
        b->raw_changed_at = get_absolute_time();
        b->repeat_ready_at = get_absolute_time();
    }
}

static void enqueue_event(uint8_t event) {
    if (queue_count >= EVENT_QUEUE_SIZE) {
        return; // queue full; discard the newest press
    }
    event_queue[queue_tail] = event;
    queue_tail = (uint8_t)((queue_tail + 1) % EVENT_QUEUE_SIZE);
    queue_count++;
}

static bool dequeue_event(uint8_t *event) {
    if (queue_count == 0) {
        return false;
    }
    *event = event_queue[queue_head];
    queue_head = (uint8_t)((queue_head + 1) % EVENT_QUEUE_SIZE);
    queue_count--;
    return true;
}

// True when the press at the head of the queue is a quote button. Used to
// decide whether the current quote needs a separator before the next one.
static bool next_queued_is_quote(void) {
    if (queue_count == 0) {
        return false;
    }
    uint8_t next = event_queue[queue_head];
    return next == EVENT_QUOTE_1 || next == EVENT_QUOTE_2;
}

static void cancel_quote_action(absolute_time_t now);

static bool ctrl_c_lockout_active(void) {
    // Start ignoring SW1/SW2 as soon as SW3 goes low, and keep ignoring them
    // until SW3's release has been debounced too.
    return buttons[EVENT_CTRL_C].raw_pressed || buttons[EVENT_CTRL_C].stable_pressed;
}

static void discard_queued_quotes(void) {
    uint8_t kept[EVENT_QUEUE_SIZE];
    uint8_t kept_count = 0;

    enter_pending = false; // the lockout cancels the held-back Enter as well

    for (uint8_t i = 0; i < queue_count; i++) {
        uint8_t event = event_queue[(uint8_t)((queue_head + i) % EVENT_QUEUE_SIZE)];
        if (event == EVENT_CTRL_C) {
            kept[kept_count++] = event;
        }
    }

    for (uint8_t i = 0; i < kept_count; i++) {
        event_queue[i] = kept[i];
    }
    queue_head = 0;
    queue_tail = (uint8_t)(kept_count % EVENT_QUEUE_SIZE);
    queue_count = kept_count;
}

static void scan_buttons(absolute_time_t now) {
    bool pressed[BUTTON_COUNT] = {false};

    for (uint8_t i = 0; i < BUTTON_COUNT; i++) {
        button_t *b = &buttons[i];
        bool raw = !gpio_get(b->pin);

        if (raw != b->raw_pressed) {
            b->raw_pressed = raw;
            b->raw_changed_at = now;
        }

        // Only a debounced released->pressed transition creates an event.
        // Staying pressed for any length of time never creates another one.
        if (raw != b->stable_pressed &&
            absolute_time_diff_us(b->raw_changed_at, now) >= (DEBOUNCE_MS * 1000)) {
            b->stable_pressed = raw;
            if (raw) {
                // The press is real. REPEAT_MS only exists to swallow a
                // double-fire; with REPEAT_MS 0 every press counts.
                if (time_reached(b->repeat_ready_at)) {
                    b->repeat_ready_at = delayed_by_ms(now, REPEAT_MS);
                    pressed[i] = true;
                }
            }
        }
    }

    bool lockout = ctrl_c_lockout_active();

    if (lockout) {
        // While SW3 is down, SW1 and SW2 do nothing. Drop quote presses that
        // were waiting and stop a quote that is already in progress.
        discard_queued_quotes();
        cancel_quote_action(now);
    }

    // SW3 still queues its Ctrl+C press, but SW1 and SW2 are suppressed while
    // SW3 is down. A quote button held through the lockout does not fire after
    // SW3 is released; it must be released and pressed again.
    if (pressed[EVENT_CTRL_C]) {
        enqueue_event(EVENT_CTRL_C);
    }
    if (!lockout) {
        if (pressed[EVENT_QUOTE_1]) {
            enqueue_event(EVENT_QUOTE_1);
        }
        if (pressed[EVENT_QUOTE_2]) {
            enqueue_event(EVENT_QUOTE_2);
        }
    }
}

static const char *pick_quote(uint8_t list_index) {
    quote_list_t *list = &quote_lists[list_index];
    if (list->count == 0) {
        return NULL;
    }

    size_t choice = 0;
    if (list->count > 1) {
        do {
            choice = get_rand_32() % list->count;
        } while (list->has_last && choice == list->last);
    }

    list->last = choice;
    list->has_last = true;
    return list->items[choice];
}

static bool send_key(uint8_t modifier, uint8_t keycode) {
    uint8_t keys[6] = {0};
    keys[0] = keycode;
    return tud_hid_keyboard_report(0, modifier, keys);
}

static bool release_keys(void) {
    uint8_t keys[6] = {0};
    return tud_hid_keyboard_report(0, 0, keys);
}

static void start_next_action(absolute_time_t now) {
    if (action_kind != ACTION_NONE || !tud_mounted()) {
        return;
    }

    uint8_t event;
    if (!dequeue_event(&event)) {
        // The queue is empty, so any Enter that was held back for queued
        // presses can go out now.
        if (enter_pending) {
            enter_pending = false;
            action_kind = ACTION_ENTER;
            action_separator = false;
            action_phase = PHASE_PRESS;
            action_due = now;
        }
        return;
    }

    if (event == EVENT_QUOTE_1 || event == EVENT_QUOTE_2) {
        if (ctrl_c_lockout_active()) {
            return; // SW3 is pressed: quote buttons do nothing
        }
        const char *text = pick_quote(event == EVENT_QUOTE_1 ? 0 : 1);
        if (text == NULL) {
            return;
        }
        action_kind = ACTION_QUOTE;
        action_separator = false;
        action_text = text;
        action_text_len = strlen(text);
        action_text_pos = 0;
        action_phase = PHASE_PRESS;
        action_due = now;
    } else if (event == EVENT_CTRL_C) {
        action_kind = ACTION_CTRL_C;
        action_separator = false;
        action_phase = PHASE_PRESS;
        action_due = now;
    }
}

static void cancel_quote_action(absolute_time_t now) {
    if (action_kind != ACTION_QUOTE) {
        return;
    }

    action_separator = false;

    if (action_phase == PHASE_RELEASE) {
        // A key is currently held down. Release it as soon as possible, then
        // finish the action without typing the next character or Enter.
        action_text_pos = action_text_len;
        action_due = now;
    } else {
        action_kind = ACTION_NONE;
    }
}

static void run_action(absolute_time_t now) {
    start_next_action(now);

    if (action_kind == ACTION_NONE) {
        return;
    }

    if (!tud_mounted()) {
        // The host went away. Drop this action; the HID state is reset when
        // the device is enumerated again.
        action_kind = ACTION_NONE;
        return;
    }

    if (!time_reached(action_due) || !tud_hid_ready()) {
        return;
    }

    if (action_kind == ACTION_CTRL_C || action_kind == ACTION_ENTER) {
        if (action_phase == PHASE_PRESS) {
            uint8_t modifier = 0;
            uint8_t keycode = HID_KEY_ENTER;
            if (action_kind == ACTION_CTRL_C) {
                modifier = KEYBOARD_MODIFIER_LEFTCTRL;
                keycode = HID_KEY_C;
            }
            if (!send_key(modifier, keycode)) {
                return;
            }
            action_phase = PHASE_RELEASE;
            action_due = delayed_by_ms(now, KEY_HOLD_MS);
        } else {
            if (!release_keys()) {
                return;
            }
            action_kind = ACTION_NONE;
        }
        return;
    }

    // ACTION_QUOTE: press each character, release it, then press Enter after
    // the last character unless another press is already queued.
    if (action_phase == PHASE_PRESS) {
        if (action_text_pos >= action_text_len) {
            if (action_separator) {
                // The separating space is done; the queued quote can start.
                action_separator = false;
                enter_pending = true;
                action_kind = ACTION_NONE;
                return;
            }
            if (next_queued_is_quote()) {
                // Another quote is waiting. Type a space so the two do not run
                // into each other, and keep holding the Enter back.
                action_separator = true;
                enter_pending = true;
                action_text = QUOTE_SEPARATOR;
                action_text_len = sizeof(QUOTE_SEPARATOR) - 1;
                action_text_pos = 0;
            } else if (queue_count > 0) {
                // Only a Ctrl+C press is waiting: no separator needed, and the
                // Enter can go out once the queue drains.
                enter_pending = true;
                action_kind = ACTION_NONE;
                return;
            } else {
                // Last quote of the batch: this Enter ends the line.
                enter_pending = false;
                if (!send_key(0, HID_KEY_ENTER)) {
                    return;
                }
                action_phase = PHASE_RELEASE;
                action_due = delayed_by_ms(now, KEY_HOLD_MS);
                return;
            }
        }

        uint8_t modifier;
        uint8_t keycode;
        if (!keymap_ascii(action_text[action_text_pos], &modifier, &keycode)) {
            // Unsupported byte (for example non-ASCII text): skip it.
            action_text_pos++;
            return;
        }
        if (!send_key(modifier, keycode)) {
            return;
        }
        action_phase = PHASE_RELEASE;
        action_due = delayed_by_ms(now, KEY_HOLD_MS);
    } else {
        if (!release_keys()) {
            return;
        }
        if (action_text_pos < action_text_len) {
            action_text_pos++;
            action_phase = PHASE_PRESS;
            action_due = delayed_by_ms(now, KEY_GAP_MS);
        } else {
            action_kind = ACTION_NONE;
        }
    }
}

int main(void) {
    init_buttons();

    (void)tusb_init();
    (void)get_rand_32(); // Initialize the RNG state before the first button press.

    absolute_time_t next_tick = get_absolute_time();

    while (true) {
        tud_task();

        absolute_time_t now = get_absolute_time();
        if (time_reached(next_tick)) {
            next_tick = delayed_by_ms(now, 1);
            scan_buttons(now);
            run_action(now);
        }
    }
}
