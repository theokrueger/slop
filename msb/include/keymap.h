#ifndef MSB_KEYMAP_H
#define MSB_KEYMAP_H

#include <stdbool.h>
#include <stdint.h>

// Translate one ASCII byte into an HID keyboard modifier bitmask and keycode.
// Returns false for bytes that cannot be typed by this keyboard.
bool keymap_ascii(char c, uint8_t *modifier, uint8_t *keycode);

#endif // MSB_KEYMAP_H
