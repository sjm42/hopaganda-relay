#include "esp_crt_bundle.h"
#include "esp_eap_client.h"
#include "esp_event.h"
#include "esp_netif.h"
#include "esp_random.h"
#include "esp_sntp.h"
#include "esp_wifi.h"
#include "lwip/inet.h"
#include "lwip/sockets.h"
#include "mqtt_client.h"
#include "relay.h"
#include <time.h>

atomic_bool network_started;
static settings_t *cfg;
static esp_netif_t *station, *ap;
static atomic_bool request_ap, broker_changed, joined;
static char prefix[128], will[152];
static int profile_count;
static atomic_bool mqtt_failed;
static int subscriptions;

uint64_t utc_now(void) {
    time_t now = time(NULL);
    return now > 1700000000 ? now : 0;
}

void network_address(char *buf, size_t len) {
    esp_netif_ip_info_t info;
    esp_ip6_addr_t v6;
    strlcpy(buf, "offline", len);
    if (recovery)
        strlcpy(buf, "10.42.42.1", len);
    else if (connected && esp_netif_get_ip_info(station, &info) == ESP_OK && info.ip.addr)
        esp_ip4addr_ntoa(&info.ip, buf, len);
    else if (connected && esp_netif_get_ip6_global(station, &v6) == ESP_OK)
        inet_ntop(AF_INET6, v6.addr, buf, len);
    else
        strlcpy(buf, "offline", len);
}

static void wifi_event(void *arg, esp_event_base_t base, int32_t id, void *data) {
    if (id == WIFI_EVENT_STA_CONNECTED) {
        joined = true;
        esp_netif_create_ip6_linklocal(station);
    } else if (id == WIFI_EVENT_STA_DISCONNECTED || id == WIFI_EVENT_STA_STOP) {
        joined = false;
        connected = false;
    }
}

static bool setup_ap(void) {
    esp_netif_dhcps_stop(ap);
    esp_netif_ip_info_t ip = {0};
    IP4_ADDR(&ip.ip, 10, 42, 42, 1);
    ip.gw = ip.ip;
    IP4_ADDR(&ip.netmask, 255, 255, 255, 0);
    if (esp_netif_set_ip_info(ap, &ip) != ESP_OK || esp_netif_dhcps_start(ap) != ESP_OK)
        return false;
    wifi_config_t wifi = {.ap = {.authmode = WIFI_AUTH_WPA2_PSK, .max_connection = 2, .channel = 1}};
    strlcpy((char *)wifi.ap.ssid, ap_name, sizeof(wifi.ap.ssid));
    strlcpy((char *)wifi.ap.password, ap_password, sizeof(wifi.ap.password));
    if (esp_wifi_set_mode(WIFI_MODE_AP) != ESP_OK || esp_wifi_set_config(WIFI_IF_AP, &wifi) != ESP_OK ||
        esp_wifi_start() != ESP_OK)
        return false;
    last_ap_activity = seconds();
    recovery = true;
    network_started = true;
    // Physical USB console is the fallback if the display cannot be initialized.
    if (!oled_ok)
        printf("Setup only: %s %s http://10.42.42.1/\n", ap_name, ap_password);
    return true;
}

static bool connect_to(const profile_t *p) {
    esp_netif_dhcpc_stop(station);
    esp_netif_ip_info_t ip = {0};
    if (*p->address) {
        ip.ip.addr = inet_addr(p->address);
        ip.gw.addr = inet_addr(p->gateway);
        ip.netmask.addr = inet_addr(p->mask);
        esp_netif_dns_info_t dns = {.ip.type = ESP_IPADDR_TYPE_V4};
        dns.ip.u_addr.ip4.addr = inet_addr(p->dns);
        if (esp_netif_set_ip_info(station, &ip) != ESP_OK ||
            esp_netif_set_dns_info(station, ESP_NETIF_DNS_MAIN, &dns) != ESP_OK)
            return false;
    } else {
        esp_netif_set_ip_info(station, &ip);
        esp_err_t err = esp_netif_dhcpc_start(station);
        if (err != ESP_OK && err != ESP_ERR_ESP_NETIF_DHCP_ALREADY_STARTED)
            return false;
    }
    wifi_config_t wifi = {0};
    memcpy(wifi.sta.ssid, p->ssid, strlen(p->ssid));
    esp_wifi_sta_enterprise_disable();
    if (*p->username) {
        const char *identity = *p->identity ? p->identity : p->username;
        wifi.sta.threshold.authmode = WIFI_AUTH_WPA2_ENTERPRISE;
        if (esp_eap_client_set_identity((const unsigned char *)identity, strlen(identity)) != ESP_OK ||
            esp_eap_client_set_username((const unsigned char *)p->username, strlen(p->username)) != ESP_OK ||
            esp_eap_client_set_password((const unsigned char *)p->password, strlen(p->password)) != ESP_OK ||
            esp_eap_client_set_ca_cert((const unsigned char *)p->ca, strlen(p->ca) + 1) != ESP_OK ||
            esp_eap_client_set_domain_name(p->domain) != ESP_OK || esp_wifi_sta_enterprise_enable() != ESP_OK)
            return false;
    } else {
        wifi.sta.threshold.authmode = WIFI_AUTH_WPA2_PSK;
        wifi.sta.sae_pwe_h2e = WPA3_SAE_PWE_BOTH;
        memcpy(wifi.sta.password, p->password, strlen(p->password));
    }
    return esp_wifi_set_config(WIFI_IF_STA, &wifi) == ESP_OK && esp_wifi_connect() == ESP_OK;
}

void enter_recovery(void) { request_ap = true; }
void broker_restart(void) { broker_changed = true; }

static void wifi_task(void *arg) {
    int index = 0;
    for (;;) {
        if (request_ap || !profile_count) {
            request_ap = false;
            connected = false;
            esp_wifi_stop();
            if (setup_ap()) {
                while (!profile_count || seconds() - last_ap_activity < 900)
                    wait_ms(500);
                recovery = false;
            } else
                wait_ms(3000);
            esp_wifi_stop();
            if (!profile_count)
                continue;
        }
        if (esp_wifi_set_mode(WIFI_MODE_STA) != ESP_OK || esp_wifi_start() != ESP_OK) {
            wait_ms(3000);
            continue;
        }
        network_started = true;
        while (!request_ap) {
            joined = false;
            if (connect_to(&cfg->profiles[index])) {
                uint32_t start = seconds();
                bool had_address = false;
                while (!request_ap && (connected || (!had_address && seconds() - start < 18))) {
                    if (joined) {
                        esp_netif_ip_info_t ip;
                        esp_ip6_addr_t v6;
                        wifi_ap_record_t info;
                        if (esp_wifi_sta_get_ap_info(&info) == ESP_OK) {
                            signal_dbm = info.rssi;
                            connected = (esp_netif_get_ip_info(station, &ip) == ESP_OK && ip.ip.addr) ||
                                        esp_netif_get_ip6_global(station, &v6) == ESP_OK;
                            if (connected)
                                had_address = true;
                        }
                    }
                    wait_ms(300);
                }
            }
            connected = false;
            esp_wifi_disconnect();
            index = (index + 1) % profile_count;
            wait_ms(600);
        }
    }
}

static bool publish(esp_mqtt_client_handle_t c, const char *suffix, const void *data, int len, int qos, bool retain) {
    char topic[160];
    snprintf(topic, sizeof(topic), "%s/%s", prefix, suffix);
    return esp_mqtt_client_enqueue(c, topic, data, len, qos, retain, true) >= 0;
}

// ESP-MQTT calls this on its client task. Assemble at most one bounded
// PUBLISH at a time, retaining the topic and RETAIN bit from the first part.
static void broker_event(void *arg, esp_event_base_t base, int32_t type, void *data) {
    esp_mqtt_event_handle_t e = data;
    static char topic[160];
    static uint8_t bytes[MAX_BODY];
    static int received, total;
    static bool retained;
    if (type == MQTT_EVENT_CONNECTED) {
        subscriptions = 0;
        total = 0;
        const char *suffixes[] = {"set", "set/json", "set/text"};
        for (int i = 0; i < 3; i++) {
            char path[160];
            snprintf(path, sizeof(path), "%s/%s", prefix, suffixes[i]);
            if (esp_mqtt_client_subscribe_single(e->client, path, 1) < 0)
                mqtt_failed = true;
        }
    } else if (type == MQTT_EVENT_SUBSCRIBED) {
        if (e->data_len > 0 && e->data && (unsigned char)e->data[0] == 0x80)
            mqtt_failed = true;
        else if (++subscriptions == 3) {
            mqtt_online = publish(e->client, "availability", "online", 6, 1, true);
            if (!mqtt_online)
                mqtt_failed = true;
        }
    } else if (type == MQTT_EVENT_DISCONNECTED || type == MQTT_EVENT_ERROR) {
        mqtt_online = false;
        mqtt_failed = true;
    } else if (type == MQTT_EVENT_DATA && !broker_changed && !pending) {
        if (e->current_data_offset == 0) {
            total = 0;
            received = 0;
            if (e->topic_len < 1 || e->topic_len >= sizeof(topic) || e->total_data_len < 1 ||
                e->total_data_len > MAX_BODY || memchr(e->topic, 0, e->topic_len))
                return;
            memcpy(topic, e->topic, e->topic_len);
            topic[e->topic_len] = 0;
            retained = e->retain;
            total = e->total_data_len;
        }
        if (!total || e->current_data_offset != received || e->data_len < 0 || e->data_len > total - received) {
            total = 0;
            return;
        }
        memcpy(bytes + received, e->data, e->data_len);
        received += e->data_len;
        if (received == total) {
            hg_message(topic, bytes, total, retained, seconds(), utc_now());
            total = 0;
        }
    }
}

static void broker_task(void *arg) {
    unsigned backoff = 1;
    char client_id[32];
    snprintf(client_id, sizeof(client_id), "hopaganda-%s", device);
    for (;;) {
        if (atomic_exchange(&broker_changed, false)) {
            settings_t *fresh = calloc(1, sizeof(*fresh));
            if (!fresh) {
                broker_changed = true;
                wait_ms(1000);
                continue;
            }
            hg_config(fresh);
            cfg->broker = fresh->broker;
            free(fresh);
            backoff = 1;
        }
        broker_t *b = &cfg->broker;
        if (!*b->uri || !connected || pending) {
            wait_ms(400);
            continue;
        }
        snprintf(prefix, sizeof(prefix), "%s/relay/%s", b->root, device);
        snprintf(will, sizeof(will), "%s/availability", prefix);
        esp_mqtt_client_config_t options = {
            .broker.address.uri = b->uri,
            .credentials.client_id = client_id,
            .credentials.username = *b->username ? b->username : NULL,
            .credentials.authentication.password = *b->password ? b->password : NULL,
            .session.protocol_ver = MQTT_PROTOCOL_V_3_1_1,
            .session.disable_clean_session = false,
            .session.last_will = {.topic = will, .msg = "offline", .msg_len = 7, .qos = 1, .retain = 1},
            .network.disable_auto_reconnect = true,
            .network.timeout_ms = 8000,
            .task.stack_size = 28672,
            .outbox.limit = 16384,
            .buffer.size = 2048};
        if (!strncmp(b->uri, "mqtts://", 8)) {
            if (*b->ca)
                options.broker.verification.certificate = b->ca;
            else
                options.broker.verification.crt_bundle_attach = esp_crt_bundle_attach;
        }
        mqtt_failed = false;
        esp_mqtt_client_handle_t c = esp_mqtt_client_init(&options);
        if (c && esp_mqtt_client_register_event(c, ESP_EVENT_ANY_ID, broker_event, NULL) == ESP_OK &&
            esp_mqtt_client_start(c) == ESP_OK) {
            uint32_t begin = seconds(), heartbeat = 0, telemetry = 0;
            bool report = true;
            while (!mqtt_failed && connected && !broker_changed) {
                uint32_t now = seconds();
                if (mqtt_online) {
                    backoff = 1;
                    char buf[768];
                    uint8_t result[32];
                    int n = hg_report(result, report);
                    report = n > 0 && !publish(c, "reported", result, n, 1, true);
                    if (now >= heartbeat) {
                        n = snprintf(
                            buf, sizeof(buf),
                            "{\"relay\":\"%s\",\"uptime_s\":%lu,\"rssi_dbm\":%d,\"displays\":0,\"limit\":4096}", device,
                            (unsigned long)now, (int)signal_dbm);
                        if (publish(c, "status", buf, n, 1, true))
                            heartbeat = now + 60;
                    }
                    if (now >= telemetry) {
                        n = metrics(buf, sizeof(buf));
                        if (n > 0 && n < sizeof(buf) && publish(c, "telemetry", buf, n, 0, false))
                            telemetry = now + 300;
                    }
                } else if (now - begin > 25)
                    break;
                wait_ms(300);
            }
            if (mqtt_online)
                esp_mqtt_client_publish(c, will, "offline", 7, 1, 1);
            esp_mqtt_client_stop(c);
        }
        if (c)
            esp_mqtt_client_destroy(c);
        mqtt_online = false;
        unsigned delay = backoff * 750 + esp_random() % (backoff * 250 + 1);
        for (unsigned t = 0; t < delay && !broker_changed; t += 250)
            wait_ms(250);
        backoff = backoff < 30 ? backoff * 2 : 60;
    }
}

bool network_init(void) {
    cfg = calloc(1, sizeof(*cfg));
    if (!cfg)
        return false;
    hg_config(cfg);
    while (profile_count < 3 && *cfg->profiles[profile_count].ssid)
        profile_count++;
    if (esp_netif_init() != ESP_OK || esp_event_loop_create_default() != ESP_OK)
        return false;
    station = esp_netif_create_default_wifi_sta();
    ap = esp_netif_create_default_wifi_ap();
    wifi_init_config_t wifi = WIFI_INIT_CONFIG_DEFAULT();
    wifi.nvs_enable = false;
    if (!station || !ap || esp_wifi_init(&wifi) != ESP_OK || esp_wifi_set_storage(WIFI_STORAGE_RAM) != ESP_OK ||
        esp_event_handler_register(WIFI_EVENT, ESP_EVENT_ANY_ID, wifi_event, NULL) != ESP_OK)
        return false;
    // Start the radio before drawing the setup secret from the hardware RNG.
    if (esp_wifi_set_mode(WIFI_MODE_STA) != ESP_OK || esp_wifi_start() != ESP_OK)
        return false;
    if (!*cfg->hostname)
        snprintf(cfg->hostname, sizeof(cfg->hostname), "hg-relay-%s", device + 6);
    esp_netif_set_hostname(station, cfg->hostname);
    snprintf(ap_name, sizeof(ap_name), "Hopaganda-%s", device + 6);
    for (int i = 0; i < 16; i++)
        ap_password[i] = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"[esp_random() % 32];
    esp_wifi_stop();
    if (*cfg->ntp) {
        esp_sntp_setoperatingmode(SNTP_OPMODE_POLL);
        esp_sntp_setservername(0, cfg->ntp);
        esp_sntp_init();
    }
    return xTaskCreate(wifi_task, "profiles", 8192, NULL, 5, NULL) == pdPASS &&
           xTaskCreate(broker_task, "broker", 8192, NULL, 4, NULL) == pdPASS;
}
