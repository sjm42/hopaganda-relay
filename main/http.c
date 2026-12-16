#include "esp_http_server.h"
#include "lwip/sockets.h"
#include "relay.h"

extern const uint8_t page[] asm("_binary_index_html_start"), page_end[] asm("_binary_index_html_end");
extern const uint8_t logo[] asm("_binary_hopaganda_logo_png_start"), logo_end[] asm("_binary_hopaganda_logo_png_end");

int relay_reply(void *request, int code, const uint8_t *body, size_t length) {
    httpd_req_t *req = request;
    const char *status;
    switch (code) {
    case 200:
        status = "200 OK";
        break;
    case 201:
        status = "201 Created";
        break;
    case 202:
        status = "202 Accepted";
        break;
    case 400:
        status = "400 Bad Request";
        break;
    case 401:
        status = "401 Unauthorized";
        break;
    case 403:
        status = "403 Forbidden";
        break;
    case 404:
        status = "404 Not Found";
        break;
    case 409:
        status = "409 Conflict";
        break;
    case 413:
        status = "413 Content Too Large";
        break;
    case 422:
        status = "422 Unprocessable Content";
        break;
    case 503:
        status = "503 Unavailable";
        break;
    default:
        status = "500 Internal Server Error";
        break;
    }
    httpd_resp_set_status(req, status);
    httpd_resp_set_type(req, "application/json");
    httpd_resp_set_hdr(req, "Cache-Control", "no-store");
    if (code == 200 && !strcmp(req->uri, "/api/v1/backup"))
        httpd_resp_set_hdr(req, "Content-Disposition", "attachment; filename=relay.backup");
    return httpd_resp_send(req, (const char *)body, length);
}

static esp_err_t asset(httpd_req_t *request) {
    bool icon = !strcmp(request->uri, "/logo.png");
    httpd_resp_set_type(request, icon ? "image/png" : "text/html; charset=utf-8");
    httpd_resp_set_hdr(request, "Content-Security-Policy",
                       "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors "
                       "'none'; base-uri 'none'");
    return httpd_resp_send(request, (const char *)(icon ? logo : page), icon ? logo_end - logo : page_end - page);
}

static esp_err_t api(httpd_req_t *req) {
    if ((corrupt && strcmp(req->uri, "/api/v1/status")) || (pending && req->method != HTTP_GET)) {
        relay_reply(req, 503, (const uint8_t *)"{}", 2);
        return ESP_FAIL;
    }
    char token[148] = {0}, host[96] = {0}, header[12] = {0};
    if (httpd_req_get_hdr_value_str(req, "Host", host, sizeof(host)) != ESP_OK ||
        httpd_req_get_hdr_value_str(req, "X-Hopaganda", header, sizeof(header)) != ESP_OK || strcmp(header, "1"))
        return httpd_resp_send_err(req, HTTPD_403_FORBIDDEN, "Use X-Hopaganda: 1");
    // Restrict browser access to literal addresses (including IPv6).
    if (host[0] == '[') {
        char *end = strchr(host, ']');
        if (!end)
            return httpd_resp_send_err(req, HTTPD_400_BAD_REQUEST, "Bad Host");
        *end = 0;
        struct in6_addr v6;
        if (inet_pton(AF_INET6, host + 1, &v6) != 1)
            return httpd_resp_send_err(req, HTTPD_400_BAD_REQUEST, "Bad Host");
    } else {
        char *port = strchr(host, ':');
        if (port)
            *port = 0;
        struct in_addr v4;
        if (inet_pton(AF_INET, host, &v4) != 1)
            return httpd_resp_send_err(req, HTTPD_403_FORBIDDEN, "Open the IP address");
    }
    bool maintenance = recovery && !strcmp(host, "10.42.42.1");
    if (httpd_req_get_hdr_value_str(req, "Authorization", token, sizeof(token)) != ESP_OK)
        token[0] = 0;
    const char *method = req->method == HTTP_GET      ? "GET"
                         : req->method == HTTP_PUT    ? "PUT"
                         : req->method == HTTP_DELETE ? "DELETE"
                                                      : "POST";
    size_t max = !strcmp(req->uri, "/api/v1/restore") ? MAX_ARCHIVE : MAX_BODY;
    if (req->content_len > max) {
        relay_reply(req, 413, (const uint8_t *)"{}", 2);
        return ESP_FAIL;
    }
    uint8_t *body = malloc(req->content_len + 1);
    if (!body)
        return httpd_resp_send_err(req, HTTPD_500_INTERNAL_SERVER_ERROR, "Memory");
    size_t pos = 0;
    uint32_t start = seconds();
    while (pos < req->content_len) {
        int n = httpd_req_recv(req, (char *)body + pos, req->content_len - pos);
        if (n <= 0 || seconds() - start > 20) {
            free(body);
            return ESP_FAIL;
        }
        pos += n;
    }
    char info[768];
    metrics(info, sizeof(info));
    if (maintenance && strcmp(req->uri, "/api/v1/status"))
        last_ap_activity = seconds();
    int result = hg_http(req, method, req->uri, !strncmp(token, "Bearer ", 7) ? token + 7 : "", maintenance, body, pos,
                         seconds(), utc_now(), info);
    free(body);
    return result;
}

bool start_http(void) {
    httpd_config_t config = HTTPD_DEFAULT_CONFIG();
    config.stack_size = 40960;
    config.lru_purge_enable = true;
    config.uri_match_fn = httpd_uri_match_wildcard;
    httpd_handle_t server = NULL;
    if (httpd_start(&server, &config) != ESP_OK)
        return false;
    const httpd_uri_t routes[] = {
        {.uri = "/", .method = HTTP_GET, .handler = asset},
        {.uri = "/logo.png", .method = HTTP_GET, .handler = asset},
        {.uri = "/api/v1/*", .method = HTTP_GET, .handler = api},
        {.uri = "/api/v1/*", .method = HTTP_POST, .handler = api},
        {.uri = "/api/v1/*", .method = HTTP_PUT, .handler = api},
        {.uri = "/api/v1/*", .method = HTTP_DELETE, .handler = api},
    };
    for (int i = 0; i < sizeof(routes) / sizeof(*routes); i++)
        if (httpd_register_uri_handler(server, &routes[i]) != ESP_OK)
            return false;
    return true;
}
