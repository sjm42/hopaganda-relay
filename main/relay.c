#include "relay.h"
#include "esp_app_desc.h"
#include "esp_flash.h"
#include "esp_https_ota.h"
#include "esp_mac.h"
#include "esp_ota_ops.h"
#include "esp_psram.h"
#include "esp_task_wdt.h"
#include "nvs_flash.h"
#include "psa/crypto.h"

char device[13], ap_name[32], ap_password[17];
atomic_bool recovery, connected, mqtt_online, oled_ok, expander_ok, corrupt;
atomic_uint_fast32_t last_ap_activity;
atomic_int signal_dbm, ota_status;
static nvs_handle_t config;
static uint32_t flash_size;
static QueueHandle_t jobs;
atomic_bool pending;
static atomic_bool reboot_requested;
static atomic_uint stack_min;
static const char *tag = "relay";

bool relay_digest(const uint8_t *data, size_t len, uint8_t *out) {
    size_t written = 0;
    return psa_hash_compute(PSA_ALG_SHA_256, data, len, out, 32, &written) == PSA_SUCCESS && written == 32;
}

// Only the state owner's mutex can reach the writer. NVS blob indexing
// switches the complete snapshot atomically, including MQTT fingerprints.
bool relay_save(const uint8_t *data, size_t len) {
    return !corrupt && len <= MAX_ARCHIVE && nvs_set_blob(config, "record", data, len) == ESP_OK &&
           nvs_commit(config) == ESP_OK;
}

static bool load_state(const uint8_t *mac) {
    if (nvs_flash_init_partition("relay") != ESP_OK ||
        nvs_open_from_partition("relay", "relay", NVS_READWRITE, &config) != ESP_OK)
        return false;
    size_t n = 0;
    esp_err_t err = nvs_get_blob(config, "record", NULL, &n);
    if (err == ESP_ERR_NVS_NOT_FOUND)
        return hg_open(mac, NULL, 0);
    if (err != ESP_OK || n == 0 || n > MAX_ARCHIVE)
        return false;
    uint8_t *bytes = malloc(n);
    bool ok = bytes && nvs_get_blob(config, "record", bytes, &n) == ESP_OK && hg_open(mac, bytes, n);
    free(bytes);
    return ok;
}

// Keep the reset intent outside the partition being erased.
static bool reset_marker(bool start) {
    nvs_handle_t handle;
    if (nvs_open("maintenance", NVS_READWRITE, &handle) != ESP_OK)
        return false;
    uint8_t flag = 0;
    esp_err_t err = nvs_get_u8(handle, "reset", &flag);
    if (start) {
        err = nvs_set_u8(handle, "reset", 1);
        if (err == ESP_OK)
            err = nvs_commit(handle);
    } else if (err == ESP_ERR_NVS_NOT_FOUND)
        err = ESP_OK;
    else if (err == ESP_OK && flag) {
        err = nvs_flash_erase_partition("relay");
        if (err == ESP_OK)
            err = nvs_erase_key(handle, "reset");
        if (err == ESP_OK)
            err = nvs_commit(handle);
    }
    nvs_close(handle);
    return err == ESP_OK;
}

void factory_reset(void) {
    if (ota_status != 1 && reset_marker(true))
        esp_restart();
    ESP_LOGE(tag, "Reset unavailable");
}

static void update_task(void *arg) {
    char *url = arg;
    esp_http_client_config_t http = {.url = url, .timeout_ms = 10000, .disable_auto_redirect = true};
    esp_https_ota_config_t options = {.http_config = &http};
    esp_https_ota_handle_t ota = NULL;
    esp_app_desc_t image;
    const esp_app_desc_t *running = esp_app_get_description();
    esp_err_t err = esp_https_ota_begin(&options, &ota);
    if (err == ESP_OK) {
        err = esp_https_ota_get_img_desc(ota, &image);
        if (err == ESP_OK && (!memchr(image.version, 0, sizeof(image.version)) ||
                              strncmp(image.project_name, running->project_name, sizeof(image.project_name)) ||
                              !hg_version_ok(running->version, image.version)))
            err = ESP_ERR_INVALID_VERSION;
        if (err == ESP_OK) {
            do {
                err = esp_https_ota_perform(ota);
            } while (err == ESP_ERR_HTTPS_OTA_IN_PROGRESS);
        }
        if (err == ESP_OK && esp_https_ota_is_complete_data_received(ota)) {
            if (esp_https_ota_finish(ota) == ESP_OK)
                esp_restart();
        } else
            esp_https_ota_abort(ota);
    }
    free(url);
    ota_status = -1;
    ESP_LOGW(tag, "Update rejected or interrupted");
    vTaskDelete(NULL);
}

bool relay_action(int action, const char *url) {
    if (action == RESTART) {
        reboot_requested = true;
        return true;
    }
    if (action == BROKER) {
        broker_restart();
        return true;
    }
    if (action != OTA)
        return xQueueSend(jobs, &action, 0) == pdTRUE;
    if (ota_status == 1 || pending || !url)
        return false;
    ota_status = 1;
    char *copy = strdup(url);
    if (copy && xTaskCreate(update_task, "ota", 12288, copy, 4, NULL) == pdPASS)
        return true;
    free(copy);
    ota_status = -1;
    return false;
}

int metrics(char *buf, size_t len) {
    char ip[48];
    network_address(ip, sizeof(ip));
    return snprintf(buf, len,
                    "{\"restricted\":%d,\"idf\":\"%s\",\"board\":\"Wio-LR2021\",\"slot\":\"%s\",\"reset\":%d,"
                    "\"flash_bytes\":%lu,\"psram_bytes\":%u,\"internal_free\":%u,\"heap_min\":%u,"
                    "\"stack_min\":%u,\"ip\":\"%s\",\"rssi_dbm\":%d,\"wifi\":%d,\"mqtt\":%d,"
                    "\"oled\":%d,\"expander\":%d,\"ota\":%d,\"build\":\"%s %s\",\"commit\":\"%s\"}",
                    (int)corrupt, esp_get_idf_version(), esp_ota_get_running_partition()->label,
                    (int)esp_reset_reason(), (unsigned long)flash_size, (unsigned)esp_psram_get_size(),
                    (unsigned)heap_caps_get_free_size(MALLOC_CAP_INTERNAL), (unsigned)esp_get_minimum_free_heap_size(),
                    (unsigned)stack_min, ip, (int)signal_dbm, (int)connected, (int)mqtt_online, (int)oled_ok,
                    (int)expander_ok, (int)ota_status, __DATE__, __TIME__, RELAY_COMMIT);
}

void app_main(void) {
    uint8_t mac[6];
    ESP_ERROR_CHECK(esp_efuse_mac_get_default(mac));
    for (int i = 0; i < 6; i++)
        snprintf(device + 2 * i, 3, "%02x", mac[i]);
    esp_ota_img_states_t state;
    pending = esp_ota_get_state_partition(esp_ota_get_running_partition(), &state) == ESP_OK &&
              state == ESP_OTA_IMG_PENDING_VERIFY;
    esp_flash_get_size(NULL, &flash_size);
    ESP_LOGI(tag, "Hopaganda %s IDF %s flash %lu PSRAM %u slot %s", esp_app_get_description()->version,
             esp_get_idf_version(), (unsigned long)flash_size, (unsigned)esp_psram_get_size(),
             esp_ota_get_running_partition()->label);
    corrupt =
        nvs_flash_init() != ESP_OK || !reset_marker(false) || psa_crypto_init() != PSA_SUCCESS || !load_state(mac);
    jobs = xQueueCreate(4, sizeof(int));
    board_init();
    // Even a damaged record must leave physical recovery available. In that case
    // expose only status on a protected AP and leave the original NVS bytes intact.
    if (corrupt)
        hg_open(mac, NULL, 0);
    bool services = jobs && network_init() && start_http();
    bool ready = services && !corrupt;
    if (!ready)
        ESP_LOGE(tag, "Local services failed. Hold USER for confirmed reset.");
    bool watching = esp_task_wdt_add(NULL) == ESP_OK;
    if (!watching)
        ESP_LOGW(tag, "No task watchdog");
    uint32_t start = seconds();
    for (;;) {
        int job = 0;
        if (jobs)
            xQueueReceive(jobs, &job, 0);
        board_tick(job);
        hg_health(seconds(), recovery | connected << 1 | mqtt_online << 2 | (utc_now() != 0) << 3 | oled_ok << 4 |
                                 (ota_status == 1) << 5 | (ota_status < 0) << 6);
        stack_min = uxTaskGetStackHighWaterMark(NULL);
        if (pending && seconds() - start >= 8) {
#ifdef RELAY_ROLLBACK_PROBE
            ready = false;
#endif
            if (!ready || !network_started || esp_ota_mark_app_valid_cancel_rollback() != ESP_OK)
                esp_ota_mark_app_invalid_rollback_and_reboot();
            pending = false;
        }
        if (reboot_requested && ota_status != 1) {
            wait_ms(1000);
            esp_restart();
        }
        if (watching)
            esp_task_wdt_reset();
        wait_ms(30);
    }
}
