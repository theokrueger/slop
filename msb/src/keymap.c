#include "keymap.h"

#include "tusb.h"

// US-layout ASCII to USB HID keyboard usage translation. The quotes are meant
// to be plain ASCII; anything outside the supported set is rejected by the
// caller rather than guessed at.
bool keymap_ascii(char c, uint8_t *modifier, uint8_t *keycode) {
    uint8_t mod = 0;
    uint8_t key;

    if (c >= 'a' && c <= 'z') {
        key = (uint8_t)(HID_KEY_A + (c - 'a'));
    } else if (c >= 'A' && c <= 'Z') {
        mod = KEYBOARD_MODIFIER_LEFTSHIFT;
        key = (uint8_t)(HID_KEY_A + (c - 'A'));
    } else if (c >= '1' && c <= '9') {
        key = (uint8_t)(HID_KEY_1 + (c - '1'));
    } else if (c == '0') {
        key = HID_KEY_0;
    } else {
        switch (c) {
        case ' ':
            key = HID_KEY_SPACE;
            break;
        case '\n':
        case '\r':
            key = HID_KEY_ENTER;
            break;
        case '\t':
            key = HID_KEY_TAB;
            break;
        case '-':
            key = HID_KEY_MINUS;
            break;
        case '_':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_MINUS;
            break;
        case '=':
            key = HID_KEY_EQUAL;
            break;
        case '+':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_EQUAL;
            break;
        case '[':
            key = HID_KEY_BRACKET_LEFT;
            break;
        case '{':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_BRACKET_LEFT;
            break;
        case ']':
            key = HID_KEY_BRACKET_RIGHT;
            break;
        case '}':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_BRACKET_RIGHT;
            break;
        case '\\':
            key = HID_KEY_BACKSLASH;
            break;
        case '|':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_BACKSLASH;
            break;
        case ';':
            key = HID_KEY_SEMICOLON;
            break;
        case ':':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_SEMICOLON;
            break;
        case '\'':
            key = HID_KEY_APOSTROPHE;
            break;
        case '"':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_APOSTROPHE;
            break;
        case '`':
            key = HID_KEY_GRAVE;
            break;
        case '~':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_GRAVE;
            break;
        case ',':
            key = HID_KEY_COMMA;
            break;
        case '<':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_COMMA;
            break;
        case '.':
            key = HID_KEY_PERIOD;
            break;
        case '>':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_PERIOD;
            break;
        case '/':
            key = HID_KEY_SLASH;
            break;
        case '?':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_SLASH;
            break;
        case '!':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_1;
            break;
        case '@':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_2;
            break;
        case '#':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_3;
            break;
        case '$':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_4;
            break;
        case '%':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_5;
            break;
        case '^':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_6;
            break;
        case '&':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_7;
            break;
        case '*':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_8;
            break;
        case '(':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_9;
            break;
        case ')':
            mod = KEYBOARD_MODIFIER_LEFTSHIFT;
            key = HID_KEY_0;
            break;
        default:
            return false;
        }
    }

    *modifier = mod;
    *keycode = key;
    return true;
}
