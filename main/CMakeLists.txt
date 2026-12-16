idf_component_register(SRCS "relay.c" "network.c" "board.c" "http.c"
    PRIV_REQUIRES nvs_flash esp_wifi esp_netif esp_http_server esp_https_ota app_update
                  mqtt esp_driver_i2c esp_driver_gpio esp_psram esp_timer spi_flash wpa_supplicant mbedtls
    EMBED_FILES "../web/index.html" "../images/hopaganda-logo.png")
target_link_libraries(${COMPONENT_LIB} PRIVATE
    "${PROJECT_DIR}/target/xtensa-esp32s3-espidf/release/libhopaganda_relay.a")
execute_process(COMMAND git describe --always --dirty WORKING_DIRECTORY "${PROJECT_DIR}"
    OUTPUT_VARIABLE revision OUTPUT_STRIP_TRAILING_WHITESPACE)
target_compile_definitions(${COMPONENT_LIB} PRIVATE RELAY_COMMIT="${revision}")
if(RELAY_ROLLBACK_PROBE)
    target_compile_definitions(${COMPONENT_LIB} PRIVATE RELAY_ROLLBACK_PROBE)
endif()
target_link_options(${COMPONENT_LIB} INTERFACE "-Wl,-u,realpath")
