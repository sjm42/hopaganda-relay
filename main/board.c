#include "driver/gpio.h"
#include "driver/i2c_master.h"
#include "esp_app_desc.h"
#include "relay.h"

// Only the main task touches either device.
static i2c_master_dev_handle_t expander, oled;
static uint8_t outputs, frame[8][128];
static bool sleeping;
enum { POWER = 1 << 3, RESET = 1 << 5, LED = 1 << 6, UNUSED = (1 << 1) | (1 << 2) | (1 << 4) };

static bool write_reg(uint8_t reg, uint8_t data) {
    uint8_t msg[] = {reg, data};
    return i2c_master_transmit(expander, msg, sizeof(msg), 60) == ESP_OK;
}
static bool read_reg(uint8_t reg, uint8_t *data) {
    return i2c_master_transmit_receive(expander, &reg, 1, data, 1, 60) == ESP_OK;
}
static bool set_outputs(uint8_t value) {
    if (!write_reg(2, value))
        return false;
    outputs = value;
    return true;
}
static bool send_oled(const uint8_t *data, size_t len) { return i2c_master_transmit(oled, data, len, 80) == ESP_OK; }

void board_init(void) {
    gpio_set_direction(GPIO_NUM_46, GPIO_MODE_INPUT);
    i2c_master_bus_handle_t bus;
    i2c_master_bus_config_t config = {.i2c_port = 0,
                                      .sda_io_num = 47,
                                      .scl_io_num = 48,
                                      .clk_source = I2C_CLK_SRC_DEFAULT,
                                      .flags.enable_internal_pullup = true,
                                      .glitch_ignore_cnt = 7};
    if (i2c_new_master_bus(&config, &bus) != ESP_OK)
        return;
    i2c_device_config_t dev = {.dev_addr_length = I2C_ADDR_BIT_LEN_7, .device_address = 0x21, .scl_speed_hz = 400000};
    if (i2c_master_bus_add_device(bus, &dev, &expander) != ESP_OK)
        return;
    uint8_t direction;
    if (!read_reg(2, &outputs) || !read_reg(6, &direction) ||
        !set_outputs((outputs & ~(UNUSED | RESET | POWER)) | LED) ||
        !write_reg(6, direction & ~(UNUSED | RESET | POWER | LED)))
        return;
    expander_ok = true;
    if (!set_outputs(outputs | POWER))
        return;
    wait_ms(40);
    if (!set_outputs(outputs | RESET))
        return;
    wait_ms(60);
    dev.device_address = 0x3d;
    if (i2c_master_bus_add_device(bus, &dev, &oled) != ESP_OK)
        return;
    // CH1116 / SH1106 compatible page mode. Verify the two-column offset on the panel.
    uint8_t init[] = {0,    0xae, 0xd5, 0x80, 0xa8, 63,   0xd3, 0,    0x40, 0xad, 0x8b, 0xa1,
                      0xc8, 0xda, 0x12, 0x81, 0x80, 0xd9, 0x22, 0xdb, 0x35, 0xa4, 0xa6, 0xaf};
    oled_ok = send_oled(init, sizeof(init));
}

// Five columns per glyph, top pixel in the low bit.
static const uint8_t font[129][5] = {
    ['A'] = {126, 9, 9, 9, 126},
    ['B'] = {127, 73, 73, 73, 54},
    ['C'] = {62, 65, 65, 65, 34},
    ['D'] = {127, 65, 65, 34, 28},
    ['E'] = {127, 73, 73, 73, 65},
    ['F'] = {127, 9, 9, 9, 1},
    ['G'] = {62, 65, 73, 73, 122},
    ['H'] = {127, 8, 8, 8, 127},
    ['I'] = {65, 65, 127, 65, 65},
    ['J'] = {32, 64, 65, 63, 1},
    ['K'] = {127, 8, 20, 34, 65},
    ['L'] = {127, 64, 64, 64, 64},
    ['M'] = {127, 2, 12, 2, 127},
    ['N'] = {127, 4, 8, 16, 127},
    ['O'] = {62, 65, 65, 65, 62},
    ['P'] = {127, 9, 9, 9, 6},
    ['Q'] = {62, 65, 81, 33, 94},
    ['R'] = {127, 9, 25, 41, 70},
    ['S'] = {38, 73, 73, 73, 50},
    ['T'] = {1, 1, 127, 1, 1},
    ['U'] = {63, 64, 64, 64, 63},
    ['V'] = {31, 32, 64, 32, 31},
    ['W'] = {127, 32, 24, 32, 127},
    ['X'] = {99, 20, 8, 20, 99},
    ['Y'] = {3, 4, 120, 4, 3},
    ['Z'] = {97, 81, 73, 69, 67},
    [128] = {120, 20, 21, 20, 120},
    ['a'] = {32, 84, 84, 84, 120},
    ['b'] = {127, 72, 68, 68, 56},
    ['c'] = {56, 68, 68, 68, 32},
    ['d'] = {56, 68, 68, 72, 127},
    ['e'] = {56, 84, 84, 84, 24},
    ['f'] = {8, 126, 9, 1, 2},
    ['g'] = {8, 84, 84, 84, 60},
    ['h'] = {127, 8, 4, 4, 120},
    ['i'] = {0, 68, 125, 64, 0},
    ['j'] = {32, 64, 68, 61, 0},
    ['k'] = {127, 16, 40, 68, 0},
    ['l'] = {0, 65, 127, 64, 0},
    ['m'] = {124, 4, 24, 4, 120},
    ['n'] = {124, 8, 4, 4, 120},
    ['o'] = {56, 68, 68, 68, 56},
    ['p'] = {124, 20, 20, 20, 8},
    ['q'] = {8, 20, 20, 24, 124},
    ['r'] = {124, 8, 4, 4, 8},
    ['s'] = {72, 84, 84, 84, 32},
    ['t'] = {4, 63, 68, 64, 32},
    ['u'] = {60, 64, 64, 32, 124},
    ['v'] = {28, 32, 64, 32, 28},
    ['w'] = {60, 64, 48, 64, 60},
    ['x'] = {68, 40, 16, 40, 68},
    ['y'] = {12, 80, 80, 80, 60},
    ['z'] = {68, 100, 84, 76, 68},
    ['0'] = {62, 81, 73, 69, 62},
    ['1'] = {0, 66, 127, 64, 0},
    ['2'] = {98, 81, 73, 73, 70},
    ['3'] = {34, 65, 73, 73, 54},
    ['4'] = {24, 20, 18, 127, 16},
    ['5'] = {39, 69, 69, 69, 57},
    ['6'] = {62, 73, 73, 73, 48},
    ['7'] = {1, 113, 9, 5, 3},
    ['8'] = {54, 73, 73, 73, 54},
    ['9'] = {6, 73, 73, 73, 62},
    ['.'] = {0, 96, 96},
    [':'] = {0, 54, 54},
    ['/'] = {32, 16, 8, 4, 2},
    ['#'] = {20, 127, 20, 127, 20},
    ['-'] = {8, 8, 8, 8, 8},
    ['_'] = {64, 64, 64, 64, 64},
    ['?'] = {2, 1, 81, 9, 6},
    ['!'] = {0, 0, 95},
    ['+'] = {8, 8, 62, 8, 8},
    [','] = {0, 64, 32},
    ['@'] = {62, 65, 93, 85, 30},
    ['='] = {20, 20, 20, 20, 20},
    ['*'] = {20, 8, 62, 8, 20},
    ['('] = {0, 28, 34, 65},
    [')'] = {65, 34, 28},
};

static bool draw(const char *text, bool checker) {
    memset(frame, 0, sizeof(frame));
    int x = 0, y = 0;
    for (; *text && y < 8; text++) {
        unsigned ch = (uint8_t)*text;
        if (ch == '\n') {
            y++;
            x = 0;
            continue;
        }
        if (x > 122) {
            x = 0;
            if (++y == 8)
                break;
        }
        if (ch > 128 || (ch != ' ' && !memcmp(font[ch], font[0], 5)))
            ch = '?';
        memcpy(frame[y] + x, font[ch], 5);
        x += 6;
    }
    for (int row = 0; row < 8; row++) {
        uint8_t page[] = {0, 0xb0 + row, 2, 0x10};
        uint8_t line[129] = {0x40};
        for (int i = 0; i < 128; i++)
            line[i + 1] = checker ? ((i / 8 + row) % 2 ? 255 : 0) : frame[row][i];
        if (!send_oled(page, sizeof(page)) || !send_oled(line, sizeof(line)))
            return false;
    }
    return true;
}

static uint64_t confirm_until, preview_until, identify_until, check_until;
static uint32_t awake;
static char preview[256];
static void button(uint64_t now) {
    static bool raw, down;
    static uint64_t edge, began;
    bool pressed = !gpio_get_level(GPIO_NUM_46);
    if (pressed != raw) {
        raw = pressed;
        edge = now;
    }
    if (confirm_until && now >= confirm_until)
        confirm_until = 0;
    if (now - edge < 50 || raw == down)
        return;
    down = raw;
    awake = seconds();
    if (down) {
        began = now;
        return;
    }
    uint64_t held = now - began;
    if (confirm_until) {
        confirm_until = 0;
        factory_reset();
    } else if (held >= 10000)
        confirm_until = now + 8000;
    else if (held >= 3000)
        enter_recovery();
    else {
        hg_display(preview, true);
        preview_until = now + 5000;
    }
}

void board_tick(int action) {
    static uint64_t last;
    uint64_t now = millis();
    button(now);
    if (action == IDENTIFY)
        identify_until = now + 30000;
    if (action == SELF_TEST)
        check_until = now + 5000;
    if (action)
        awake = seconds();
    if (now - last < 200)
        return;
    last = now;
    preview[255] = 0;
    char update[256] = {0};
    update[0] = (char)0xfe;
    uint32_t timeout = hg_display(update, false);
    if ((uint8_t)update[0] != 0xfe) {
        memcpy(preview, update, sizeof(preview));
        preview_until = now + 5000;
        awake = seconds();
    }
    bool led = confirm_until          ? now % 400 < 200
               : now < identify_until ? now % 800 < 400
               : recovery             ? (now % 2000 < 200 || (now % 2000 >= 400 && now % 2000 < 600))
               : !connected           ? now % 2000 < 800
                                      : now < preview_until && preview_until - now > 4500;
    if (expander_ok && led == !!(outputs & LED))
        expander_ok = set_outputs(outputs ^ LED);
    if (!oled_ok)
        return;
    bool sleep = timeout && seconds() - awake >= timeout && !recovery && !confirm_until && now >= preview_until &&
                 now >= identify_until && now >= check_until;
    if (sleep != sleeping) {
        uint8_t command[] = {0, sleep ? 0xae : 0xaf};
        oled_ok = send_oled(command, 2);
        sleeping = sleep;
    }
    if (sleep || !oled_ok)
        return;
    char status[256], addr[48];
    network_address(addr, sizeof(addr));
    if (confirm_until)
        CONFIG_STRING(status, "FACTORY RESET?\nPress USER again\nor wait to cancel");
    else if (corrupt)
        snprintf(status, sizeof(status), "Storage error\nHold USER 10s\nfor reset\n%s\n%s", ap_name, ap_password);
    else if (now < identify_until)
        snprintf(status, sizeof(status), "Identify\nHopaganda-%s\n%s", device + 6, addr);
    else if (now < preview_until)
        CONFIG_STRING(status, preview);
    else if (recovery)
        snprintf(status, sizeof(status), "Setup Wi-Fi\n%s\n%s\n\nhttp://10.42.42.1", ap_name, ap_password);
    else
        snprintf(status, sizeof(status), "Hopaganda %s\n%s\n%s\n%d dBm\nMQTT %s\n0 displays",
                 esp_app_get_description()->version, device + 6, addr, (int)signal_dbm,
                 mqtt_online ? "online" : "offline");
    static char previous[256];
    static bool pattern;
    if (strcmp(previous, status) || pattern != (now < check_until)) {
        pattern = now < check_until;
        oled_ok = draw(status, pattern);
        CONFIG_STRING(previous, status);
    }
}
