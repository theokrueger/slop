cmake_minimum_required(VERSION 3.13)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

if (NOT DEFINED PICO_BOARD)
    set(PICO_BOARD pico CACHE STRING "Pico board variant")
endif()

include(${CMAKE_CURRENT_LIST_DIR}/pico_sdk_import.cmake)

project(oruga_msb C CXX ASM)

pico_sdk_init()

add_executable(oruga_msb
    src/main.c
    src/keymap.c
    src/usb_descriptors.c
)

target_include_directories(oruga_msb PRIVATE include)

target_link_libraries(oruga_msb PRIVATE
    pico_stdlib
    pico_rand
    tinyusb_device
    tinyusb_board
)

# This firmware owns the USB port through TinyUSB's HID device class. Keep the
# SDK's stdio USB and UART drivers out of the way.
pico_enable_stdio_usb(oruga_msb 0)
pico_enable_stdio_uart(oruga_msb 0)

pico_add_extra_outputs(oruga_msb)
