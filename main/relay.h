#pragma once
#include "esp_log.h"
#include "esp_system.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MAX_ARCHIVE (96 * 1024)
#define MAX_BODY 16384
#define CONFIG_STRING(dst, src) strlcpy(dst, src, sizeof(dst))
typedef struct {
    char ssid[33], password[128], username[128], identity[128], domain[128], ca[8193];
    char address[16], mask[16], gateway[16], dns[16];
} profile_t;
typedef struct {
    char uri[256], root[97], username[128], password[256], ca[8193];
} broker_t;
typedef struct {
    profile_t profiles[3];
    char hostname[32], ntp[128];
    broker_t broker;
} settings_t;

void hg_health(uint64_t uptime, uint8_t flags);
bool hg_open(const uint8_t *id, const uint8_t *data, size_t len);
void hg_config(settings_t *settings);
int hg_http(void *req, const char *method, const char *path, const char *token, bool ap, const uint8_t *body,
            size_t len, uint64_t seconds, uint64_t utc, const char *system);
bool hg_message(const char *topic, const uint8_t *data, size_t len, bool retained, uint64_t seconds, uint64_t utc);
int hg_report(uint8_t *out, bool force);
uint32_t hg_display(char *text, bool force);
bool hg_version_ok(const char *current, const char *candidate);
bool relay_save(const uint8_t *data, size_t len);
bool relay_digest(const uint8_t *data, size_t len, uint8_t *out);
int relay_reply(void *req, int status, const uint8_t *body, size_t len);
bool relay_action(int action, const char *url);

enum { IDENTIFY = 1, SELF_TEST, RESTART, BROKER, OTA };
extern char device[13], ap_name[32], ap_password[17];
extern atomic_bool pending, network_started, recovery, connected, mqtt_online, oled_ok, expander_ok, corrupt;
extern atomic_uint_fast32_t last_ap_activity;
extern atomic_int signal_dbm, ota_status;
static inline uint32_t seconds(void) { return esp_timer_get_time() / 1000000; }
static inline uint64_t millis(void) { return esp_timer_get_time() / 1000; }
static inline void wait_ms(int ms) { vTaskDelay(pdMS_TO_TICKS(ms) + 1); }
uint64_t utc_now(void);
void factory_reset(void);
void board_init(void);
void board_tick(int action);
void enter_recovery(void);
bool network_init(void);
void broker_restart(void);
bool start_http(void);
void network_address(char *buf, size_t size);
int metrics(char *buf, size_t len);
