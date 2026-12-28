// SPDX-License-Identifier: MIT OR Apache-2.0
// Clean-room ESP32 BLE Wake Beacon for Nintendo Switch 2 + GameStream LAN Pairing.
//
// Features:
// - Connects to 2.4 GHz Wi-Fi and advertises on LAN via UDP broadcast (port 47995) + mDNS (_ns2wake._tcp).
// - Supports authenticated pairing with Luckfox PicoKVM (`POST /pair`), storing the shared token in NVS.
// - One-click BLE Learn Mode (`POST /learn`): passively sniffs the 31-byte Switch 2 BLE wake advertisement
//   (Company ID 0x0553, VID 0x057E, wake flag 0x81) and sender MAC from an already-paired Joy-Con 2 / Pro 2.
// - Remote Wake (`POST /wake`): temporarily broadcasts the learned raw BLE wake burst using the learned
//   controller MAC on channels 37/38/39 for ~1.8s, then stops advertising cleanly so real controllers never conflict.

#include <Arduino.h>
#include <ESPmDNS.h>
#include <Preferences.h>
#include <WebServer.h>
#include <WiFi.h>
#include <WiFiUdp.h>

#include <esp32-hal-alloc-ble-mem.h>
#include <esp_bt.h>
#include <esp_bt_device.h>
#include <esp_bt_main.h>
#include <esp_gap_ble_api.h>
#include <esp_mac.h>
#include <esp_wifi.h>

#include "wifi_secrets.h"

static constexpr uint16_t HTTP_PORT = 80;
static constexpr uint16_t DISCOVERY_UDP_PORT = 47995;
static constexpr uint32_t BEACON_INTERVAL_UNPAIRED_MS = 2000;
static constexpr uint32_t BEACON_INTERVAL_PAIRED_MS = 10000;
static constexpr uint32_t WIFI_RETRY_INTERVAL_MS = 10000;
static constexpr uint32_t WIFI_WATCHDOG_REBOOT_MS = 180000;  // 3 min offline -> self-heal reboot
static constexpr uint32_t DEFAULT_WAKE_DURATION_MS = 1800;
static constexpr uint32_t DEFAULT_LEARN_DURATION_SECS = 30;

static WebServer server(HTTP_PORT);
static WiFiUDP udp;
static Preferences prefs;

// Persisted pairing state (ESP32 <-> PicoKVM)
static bool g_paired = false;
static String g_auth_token;
static String g_paired_host;
static String g_device_id;
static uint8_t g_factory_wifi_mac[6] = {0};

// Persisted Switch 2 BLE wake packet state
static bool g_learned = false;
static uint8_t g_ctrl_mac[6] = {0};
static uint8_t g_ctrl_addr_type = BLE_ADDR_TYPE_PUBLIC;
static uint8_t g_adv_raw[31] = {0};
static size_t g_adv_raw_len = 0;

// Runtime BLE state
static volatile bool g_ble_ready = false;
static volatile bool g_learning = false;
static volatile bool g_learn_captured = false;
static volatile bool g_waking = false;
static volatile bool g_adv_start_pending = false;
static uint32_t g_wake_stop_at_ms = 0;
static uint32_t g_learn_stop_at_ms = 0;
static uint32_t g_reboot_at_ms = 0;
static uint32_t g_last_beacon_ms = 0;
static uint32_t g_last_wifi_retry_ms = 0;
static uint32_t g_wifi_down_since_ms = 0;
static bool g_net_services_started = false;
static IPAddress g_last_local_ip(0, 0, 0, 0);

static String format_mac(const uint8_t mac[6]) {
  char buf[18];
  snprintf(buf, sizeof(buf), "%02X:%02X:%02X:%02X:%02X:%02X",
           mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
  return String(buf);
}

static String format_hex(const uint8_t *data, size_t len) {
  String out;
  out.reserve(len * 2);
  char tmp[3];
  for (size_t i = 0; i < len; ++i) {
    snprintf(tmp, sizeof(tmp), "%02X", data[i]);
    out += tmp;
  }
  return out;
}

static bool parse_hex_bytes(const String &hex, uint8_t *out, size_t max_len, size_t *out_len) {
  String clean;
  clean.reserve(hex.length());
  for (size_t i = 0; i < hex.length(); ++i) {
    char c = hex[i];
    if (isxdigit((unsigned char)c)) {
      clean += c;
    } else if (c == ':' || c == '-' || c == ' ') {
      continue;
    } else {
      return false;
    }
  }
  if (clean.length() == 0 || (clean.length() % 2) != 0) {
    return false;
  }
  size_t n = clean.length() / 2;
  if (n > max_len) {
    return false;
  }
  for (size_t i = 0; i < n; ++i) {
    char pair[3] = {clean[i * 2], clean[i * 2 + 1], '\0'};
    out[i] = (uint8_t)strtoul(pair, nullptr, 16);
  }
  *out_len = n;
  return true;
}

static String active_bt_mac_str() {
  const uint8_t *addr = esp_bt_dev_get_address();
  if (!addr) {
    return String("uninitialized");
  }
  return format_mac(addr);
}

static void save_state_to_nvs() {
  prefs.begin("ns2waker", false);
  prefs.putBool("paired", g_paired);
  prefs.putString("token", g_auth_token);
  prefs.putString("host", g_paired_host);
  prefs.putBool("learned", g_learned);
  if (g_learned && g_adv_raw_len > 0) {
    prefs.putBytes("ctrl_mac", g_ctrl_mac, 6);
    prefs.putUChar("addr_type", g_ctrl_addr_type);
    prefs.putBytes("adv_raw", g_adv_raw, g_adv_raw_len);
    prefs.putUChar("adv_len", (uint8_t)g_adv_raw_len);
  }
  prefs.end();
}

static void load_state_from_nvs() {
  prefs.begin("ns2waker", true);
  g_paired = prefs.getBool("paired", false);
  g_auth_token = prefs.getString("token", "");
  g_paired_host = prefs.getString("host", "");
  g_learned = prefs.getBool("learned", false);
  if (g_learned) {
    size_t mlen = prefs.getBytes("ctrl_mac", g_ctrl_mac, 6);
    g_ctrl_addr_type = prefs.getUChar("addr_type", BLE_ADDR_TYPE_PUBLIC);
    uint8_t alen = prefs.getUChar("adv_len", 0);
    if (mlen == 6 && alen > 0 && alen <= sizeof(g_adv_raw)) {
      g_adv_raw_len = prefs.getBytes("adv_raw", g_adv_raw, alen);
      if (g_adv_raw_len != alen) {
        g_learned = false;
        g_adv_raw_len = 0;
      }
    } else {
      g_learned = false;
      g_adv_raw_len = 0;
    }
  }
  prefs.end();
}

static void clear_pairing_nvs() {
  g_paired = false;
  g_auth_token = "";
  g_paired_host = "";
  save_state_to_nvs();
}

// Inspect a raw BLE advertisement payload to check if it is a Nintendo Switch 2 wake packet:
// AD Type 0xFF (Manufacturer Specific Data) with:
//   Company ID: 53 05 (Nintendo 0x0553 LE)
//   VID:        7E 05 (Nintendo 0x057E LE at offset +5..+6 inside mfg data)
//   Wake flag:  0x81  (at offset +11 inside mfg data, i.e. byte 16 of full 31-byte adv)
static bool is_switch2_wake_adv(const uint8_t *adv, uint8_t adv_len, bool *is_nintendo_mfg) {
  *is_nintendo_mfg = false;
  uint8_t idx = 0;
  while (idx + 1 < adv_len) {
    uint8_t field_len = adv[idx];
    if (field_len == 0 || idx + 1 + field_len > adv_len) {
      break;
    }
    uint8_t ad_type = adv[idx + 1];
    const uint8_t *data = &adv[idx + 2];
    uint8_t data_len = field_len - 1;
    if (ad_type == 0xFF && data_len >= 12) {
      if (data[0] == 0x53 && data[1] == 0x05) {
        *is_nintendo_mfg = true;
        if (data[5] == 0x7E && data[6] == 0x05 && data[11] == 0x81) {
          return true;
        }
      }
    }
    idx += (uint8_t)(1 + field_len);
  }
  return false;
}

static esp_ble_adv_params_t build_adv_params() {
  esp_ble_adv_params_t params = {};
  params.adv_int_min = 0x20;  // 20 ms
  params.adv_int_max = 0x30;  // 30 ms
  params.adv_type = ADV_TYPE_IND;
  params.own_addr_type = (g_ctrl_addr_type == BLE_ADDR_TYPE_RANDOM)
                             ? BLE_ADDR_TYPE_RANDOM
                             : BLE_ADDR_TYPE_PUBLIC;
  params.channel_map = ADV_CHNL_ALL;
  params.adv_filter_policy = ADV_FILTER_ALLOW_SCAN_ANY_CON_ANY;
  return params;
}

static void gap_callback(esp_gap_ble_cb_event_t event, esp_ble_gap_cb_param_t *param) {
  switch (event) {
    case ESP_GAP_BLE_SCAN_PARAM_SET_COMPLETE_EVT:
      if (g_learning) {
        esp_ble_gap_start_scanning(DEFAULT_LEARN_DURATION_SECS);
      }
      break;

    case ESP_GAP_BLE_SCAN_RESULT_EVT: {
      if (!g_learning || g_learn_captured) {
        break;
      }
      const auto &rst = param->scan_rst;
      if (rst.search_evt == ESP_GAP_SEARCH_INQ_RES_EVT && rst.adv_data_len > 0) {
        bool is_nintendo = false;
        bool is_wake = is_switch2_wake_adv(rst.ble_adv, rst.adv_data_len, &is_nintendo);
        if (is_nintendo) {
          Serial.printf("[BLE-LEARN] Nintendo adv from %s (type=%u, rssi=%d, len=%u, wake=%s): %s\n",
                        format_mac(rst.bda).c_str(),
                        (unsigned)rst.ble_addr_type,
                        rst.rssi,
                        (unsigned)rst.adv_data_len,
                        is_wake ? "YES" : "no",
                        format_hex(rst.ble_adv, rst.adv_data_len).c_str());
        }
        if (is_wake && rst.adv_data_len <= sizeof(g_adv_raw)) {
          memcpy(g_ctrl_mac, rst.bda, 6);
          g_ctrl_addr_type = (rst.ble_addr_type == BLE_ADDR_TYPE_RANDOM)
                                 ? BLE_ADDR_TYPE_RANDOM
                                 : BLE_ADDR_TYPE_PUBLIC;
          memcpy(g_adv_raw, rst.ble_adv, rst.adv_data_len);
          g_adv_raw_len = rst.adv_data_len;
          g_learned = true;
          g_learn_captured = true;
          g_learning = false;
          esp_ble_gap_stop_scanning();
          Serial.printf("[BLE-LEARN] CAPTURED Switch 2 wake packet! MAC=%s len=%u\n",
                        format_mac(g_ctrl_mac).c_str(),
                        (unsigned)g_adv_raw_len);
        }
      } else if (rst.search_evt == ESP_GAP_SEARCH_INQ_CMPL_EVT) {
        g_learning = false;
      }
      break;
    }

    case ESP_GAP_BLE_ADV_DATA_RAW_SET_COMPLETE_EVT:
      if (g_adv_start_pending) {
        g_adv_start_pending = false;
        esp_ble_adv_params_t adv_params = build_adv_params();
        esp_err_t err = esp_ble_gap_start_advertising(&adv_params);
        if (err != ESP_OK) {
          Serial.printf("[BLE-WAKE] start_advertising failed: %d\n", (int)err);
          g_waking = false;
        } else {
          Serial.println("[BLE-WAKE] Advertising Switch 2 wake burst...");
        }
      }
      break;

    case ESP_GAP_BLE_ADV_STOP_COMPLETE_EVT:
      g_waking = false;
      Serial.println("[BLE-WAKE] Advertising stopped.");
      break;

    default:
      break;
  }
}

static bool init_ble_stack() {
  // Apply learned controller public MAC BEFORE initializing BT controller on ESP32-D0WD!
  // Note: On ESP32, esp_read_mac(ESP_MAC_BT) computes base_mac[5] + 2 (wrapping uint8_t).
  // We preserve the factory Wi-Fi STA MAC separately so Wi-Fi DHCP IP never changes.
  if (g_learned && g_ctrl_addr_type == BLE_ADDR_TYPE_PUBLIC) {
    uint8_t base_for_bt[6];
    memcpy(base_for_bt, g_ctrl_mac, 6);
    base_for_bt[5] = (uint8_t)(base_for_bt[5] - 2);
    esp_err_t mac_err = esp_base_mac_addr_set(base_for_bt);
    Serial.printf("[BLE] Applied spoofed base MAC for BT target %s (err=%d)\n",
                  format_mac(g_ctrl_mac).c_str(), (int)mac_err);
  }

  if (!btStartMode(BT_MODE_BLE)) {
    Serial.println("[BLE] btStartMode(BT_MODE_BLE) failed");
    return false;
  }
  // Cap BLE TX power right after BT controller enable to reduce current spikes on USB ports
  esp_ble_tx_power_set(ESP_BLE_PWR_TYPE_DEFAULT, ESP_PWR_LVL_P3);
  esp_ble_tx_power_set(ESP_BLE_PWR_TYPE_ADV, ESP_PWR_LVL_P6);
  esp_ble_tx_power_set(ESP_BLE_PWR_TYPE_SCAN, ESP_PWR_LVL_P3);

  esp_err_t err = esp_bluedroid_init();
  if (err != ESP_OK) {
    Serial.printf("[BLE] esp_bluedroid_init failed: %d\n", (int)err);
    return false;
  }
  err = esp_bluedroid_enable();
  if (err != ESP_OK) {
    Serial.printf("[BLE] esp_bluedroid_enable failed: %d\n", (int)err);
    return false;
  }
  err = esp_ble_gap_register_callback(gap_callback);
  if (err != ESP_OK) {
    Serial.printf("[BLE] esp_ble_gap_register_callback failed: %d\n", (int)err);
    return false;
  }

  if (g_learned && g_ctrl_addr_type == BLE_ADDR_TYPE_RANDOM) {
    esp_ble_gap_set_rand_addr(g_ctrl_mac);
  }

  Serial.printf("[BLE] Ready. Active BT public MAC = %s\n", active_bt_mac_str().c_str());
  g_ble_ready = true;
  return true;
}

static bool start_ble_learn(uint32_t duration_secs) {
  if (!g_ble_ready || g_waking) {
    return false;
  }
  g_learn_captured = false;
  g_learning = true;
  g_learn_stop_at_ms = millis() + duration_secs * 1000UL;

  esp_ble_scan_params_t scan_params = {};
  scan_params.scan_type = BLE_SCAN_TYPE_PASSIVE;
  scan_params.own_addr_type = BLE_ADDR_TYPE_PUBLIC;
  scan_params.scan_filter_policy = BLE_SCAN_FILTER_ALLOW_ALL;
  scan_params.scan_interval = 0x50;  // 50 ms
  scan_params.scan_window = 0x50;    // 50 ms (100% duty cycle)
  scan_params.scan_duplicate = BLE_SCAN_DUPLICATE_DISABLE;

  esp_err_t err = esp_ble_gap_set_scan_params(&scan_params);
  if (err != ESP_OK) {
    Serial.printf("[BLE-LEARN] set_scan_params failed: %d\n", (int)err);
    g_learning = false;
    return false;
  }
  Serial.printf("[BLE-LEARN] Passive BLE scan started for %lus. Press HOME on paired Joy-Con 2 / Pro 2!\n",
                (unsigned long)duration_secs);
  return true;
}

static bool trigger_ble_wake(uint32_t duration_ms) {
  if (!g_ble_ready || !g_learned || g_adv_raw_len == 0) {
    return false;
  }
  if (g_learning) {
    g_learning = false;
    esp_ble_gap_stop_scanning();
  }
  if (g_waking) {
    g_wake_stop_at_ms = millis() + duration_ms;
    return true;
  }
  if (g_ctrl_addr_type == BLE_ADDR_TYPE_RANDOM) {
    esp_ble_gap_set_rand_addr(g_ctrl_mac);
  }
  g_waking = true;
  g_adv_start_pending = true;
  g_wake_stop_at_ms = millis() + duration_ms;

  esp_err_t err = esp_ble_gap_config_adv_data_raw(g_adv_raw, (uint32_t)g_adv_raw_len);
  if (err != ESP_OK) {
    Serial.printf("[BLE-WAKE] config_adv_data_raw failed: %d\n", (int)err);
    g_waking = false;
    g_adv_start_pending = false;
    return false;
  }
  return true;
}

static bool check_auth() {
  if (!g_paired) {
    return true;
  }
  String provided = server.header("X-Wake-Token");
  if (provided.isEmpty() && server.hasArg("token")) {
    provided = server.arg("token");
  }
  if (provided == g_auth_token) {
    return true;
  }
  server.send(401, "application/json", "{\"ok\":false,\"error\":\"unauthorized\"}");
  return false;
}

static String build_status_json() {
  String json = "{";
  json += "\"ok\":true";
  json += ",\"service\":\"gamestream-ns2-waker\"";
  json += ",\"id\":\"" + g_device_id + "\"";
  json += ",\"ip\":\"" + WiFi.localIP().toString() + "\"";
  json += ",\"port\":" + String(HTTP_PORT);
  json += ",\"ssid\":\"" + WiFi.SSID() + "\"";
  json += ",\"rssi\":" + String(WiFi.RSSI());
  json += ",\"paired\":" + String(g_paired ? "true" : "false");
  json += ",\"paired_host\":\"" + g_paired_host + "\"";
  json += ",\"learned\":" + String(g_learned ? "true" : "false");
  json += ",\"learning\":" + String(g_learning ? "true" : "false");
  json += ",\"waking\":" + String(g_waking ? "true" : "false");
  json += ",\"bt_mac_active\":\"" + active_bt_mac_str() + "\"";
  if (g_learned) {
    json += ",\"controller_mac\":\"" + format_mac(g_ctrl_mac) + "\"";
    json += ",\"addr_type\":" + String(g_ctrl_addr_type);
    json += ",\"adv_hex\":\"" + format_hex(g_adv_raw, g_adv_raw_len) + "\"";
  }
  json += ",\"uptime_s\":" + String(millis() / 1000UL);
  json += "}";
  return json;
}

static void send_udp_beacon(const IPAddress &dst_ip, uint16_t dst_port) {
  if (WiFi.status() != WL_CONNECTED || !g_net_services_started) {
    return;
  }
  String payload = "{";
  payload += "\"service\":\"gamestream-ns2-waker\"";
  payload += ",\"id\":\"" + g_device_id + "\"";
  payload += ",\"ip\":\"" + WiFi.localIP().toString() + "\"";
  payload += ",\"port\":" + String(HTTP_PORT);
  payload += ",\"paired\":" + String(g_paired ? "true" : "false");
  payload += ",\"learned\":" + String(g_learned ? "true" : "false");
  payload += "}\n";

  udp.beginPacket(dst_ip, dst_port);
  udp.write((const uint8_t *)payload.c_str(), payload.length());
  udp.endPacket();
}

static void broadcast_udp_beacon() {
  IPAddress subnet_brd = WiFi.broadcastIP();
  if (subnet_brd != IPAddress(0, 0, 0, 0) && subnet_brd != IPAddress(255, 255, 255, 255)) {
    send_udp_beacon(subnet_brd, DISCOVERY_UDP_PORT);
  }
  send_udp_beacon(IPAddress(255, 255, 255, 255), DISCOVERY_UDP_PORT);
}

static void ensure_network_services_started() {
  IPAddress cur_ip = WiFi.localIP();
  if (cur_ip == IPAddress(0, 0, 0, 0)) {
    return;
  }
  if (g_net_services_started && cur_ip == g_last_local_ip) {
    return;
  }

  g_last_local_ip = cur_ip;
  g_wifi_down_since_ms = 0;

  MDNS.end();
  if (MDNS.begin("ns2-waker")) {
    MDNS.addService("ns2wake", "tcp", HTTP_PORT);
    Serial.println("[MDNS] Advertising ns2-waker.local (_ns2wake._tcp)");
  }

  udp.stop();
  if (udp.begin(DISCOVERY_UDP_PORT)) {
    g_net_services_started = true;
    g_last_beacon_ms = millis();
    Serial.printf("[NET] Ready on IP=%s (brd=%s) RSSI=%d; UDP discovery on :%u\n",
                  cur_ip.toString().c_str(),
                  WiFi.broadcastIP().toString().c_str(),
                  WiFi.RSSI(),
                  DISCOVERY_UDP_PORT);
    broadcast_udp_beacon();
  } else {
    g_net_services_started = false;
    Serial.printf("[NET] ERROR: udp.begin(%u) failed\n", DISCOVERY_UDP_PORT);
  }
}

static void handle_status() {
  server.send(200, "application/json", build_status_json());
}

static void handle_pair() {
  if (g_paired) {
    String cur = server.header("X-Wake-Token");
    if (cur.isEmpty() && server.hasArg("token")) {
      cur = server.arg("token");
    }
    if (cur != g_auth_token) {
      server.send(409, "application/json",
                  "{\"ok\":false,\"error\":\"already_paired\",\"hint\":\"unpair via serial or pass existing token\"}");
      return;
    }
  }
  String token = server.arg("token");
  String host = server.arg("host");
  if (token.length() < 16) {
    server.send(400, "application/json", "{\"ok\":false,\"error\":\"token must be >= 16 chars\"}");
    return;
  }
  g_auth_token = token;
  g_paired_host = host.isEmpty() ? server.client().remoteIP().toString() : host;
  g_paired = true;
  save_state_to_nvs();
  Serial.printf("[PAIR] Paired with host=%s\n", g_paired_host.c_str());
  server.send(200, "application/json", build_status_json());
}

static void handle_unpair() {
  if (!check_auth()) {
    return;
  }
  clear_pairing_nvs();
  Serial.println("[PAIR] Unpaired cleanly.");
  server.send(200, "application/json", build_status_json());
}

static void handle_learn() {
  if (!check_auth()) {
    return;
  }
  uint32_t secs = DEFAULT_LEARN_DURATION_SECS;
  if (server.hasArg("seconds")) {
    uint32_t req = (uint32_t)server.arg("seconds").toInt();
    if (req >= 5 && req <= 120) {
      secs = req;
    }
  }
  if (!start_ble_learn(secs)) {
    server.send(503, "application/json", "{\"ok\":false,\"error\":\"ble_learn_start_failed\"}");
    return;
  }
  server.send(200, "application/json",
              "{\"ok\":true,\"learning\":true,\"hint\":\"Press HOME on paired Joy-Con 2 or Pro 2 now\"}");
}

static void handle_set_manual() {
  if (!check_auth()) {
    return;
  }
  String mac_hex = server.arg("controller_mac");
  String adv_hex = server.arg("adv_hex");
  uint8_t new_mac[6];
  uint8_t new_adv[31];
  size_t mac_len = 0;
  size_t adv_len = 0;
  if (!parse_hex_bytes(mac_hex, new_mac, 6, &mac_len) || mac_len != 6) {
    server.send(400, "application/json", "{\"ok\":false,\"error\":\"invalid controller_mac\"}");
    return;
  }
  if (!parse_hex_bytes(adv_hex, new_adv, sizeof(new_adv), &adv_len) || adv_len < 16) {
    server.send(400, "application/json", "{\"ok\":false,\"error\":\"invalid adv_hex\"}");
    return;
  }
  memcpy(g_ctrl_mac, new_mac, 6);
  g_ctrl_addr_type = server.hasArg("addr_type") ? (uint8_t)server.arg("addr_type").toInt()
                                                : BLE_ADDR_TYPE_PUBLIC;
  memcpy(g_adv_raw, new_adv, adv_len);
  g_adv_raw_len = adv_len;
  g_learned = true;
  save_state_to_nvs();
  g_reboot_at_ms = millis() + 800;
  server.send(200, "application/json",
              "{\"ok\":true,\"learned\":true,\"rebooting\":true}");
}

static void handle_wake() {
  if (!check_auth()) {
    return;
  }
  if (!g_learned) {
    server.send(409, "application/json",
                "{\"ok\":false,\"error\":\"not_learned\",\"hint\":\"Run ./wake learn first\"}");
    return;
  }
  uint32_t dur = DEFAULT_WAKE_DURATION_MS;
  if (server.hasArg("ms")) {
    uint32_t req = (uint32_t)server.arg("ms").toInt();
    if (req >= 300 && req <= 5000) {
      dur = req;
    }
  }
  if (!trigger_ble_wake(dur)) {
    server.send(503, "application/json", "{\"ok\":false,\"error\":\"ble_wake_failed\"}");
    return;
  }
  String resp = "{";
  resp += "\"ok\":true,\"waking\":true,\"duration_ms\":" + String(dur);
  resp += ",\"controller_mac\":\"" + format_mac(g_ctrl_mac) + "\"";
  resp += ",\"bt_mac_active\":\"" + active_bt_mac_str() + "\"";
  resp += "}";
  server.send(200, "application/json", resp);
}

static void connect_wifi() {
  WiFi.persistent(false);
  WiFi.setAutoReconnect(true);
  WiFi.mode(WIFI_STA);
  // Lower Wi-Fi TX power (11 dBm) and skip boot-time active channel scan to minimize
  // peak current spikes and prevent brownout resets on current-limited PC USB ports.
  WiFi.setTxPower(WIFI_POWER_11dBm);
  // Restore factory Wi-Fi STA MAC so spoofing BT MAC never changes Wi-Fi MAC / DHCP IP
  esp_wifi_set_mac(WIFI_IF_STA, g_factory_wifi_mac);
  WiFi.setHostname("ns2-waker");
  WiFi.setSleep(false);

  Serial.printf("[WIFI] Connecting directly to '%s' (tx=11dBm)...\n", WIFI_SSID);
  WiFi.begin(WIFI_SSID, WIFI_PASSWORD);
  uint32_t start = millis();
  while (WiFi.status() != WL_CONNECTED && millis() - start < 20000) {
    delay(250);
    Serial.print(".");
  }
  Serial.println();
  if (WiFi.status() == WL_CONNECTED) {
    Serial.printf("[WIFI] Connected! IP=%s RSSI=%d\n",
                  WiFi.localIP().toString().c_str(), WiFi.RSSI());
    ensure_network_services_started();
  } else {
    g_wifi_down_since_ms = millis();
    g_last_wifi_retry_ms = g_wifi_down_since_ms;
    Serial.println("[WIFI] Failed to connect within 20s; will retry and auto-start UDP/mDNS once online.");
  }
}

static void handle_serial_commands() {
  if (!Serial.available()) {
    return;
  }
  String line = Serial.readStringUntil('\n');
  line.trim();
  if (line == "status") {
    Serial.println(build_status_json());
  } else if (line == "learn") {
    start_ble_learn(DEFAULT_LEARN_DURATION_SECS);
  } else if (line == "wake") {
    trigger_ble_wake(DEFAULT_WAKE_DURATION_MS);
  } else if (line == "unpair") {
    clear_pairing_nvs();
    Serial.println("[SERIAL] Unpaired.");
  } else if (line == "reboot") {
    ESP.restart();
  }
}

void setup() {
  // Drop CPU from 240 MHz -> 80 MHz before radio init (minimum for Wi-Fi+BLE; cuts active
  // current draw and prevents BOD brownout loops on weak USB ports / thin cables).
  setCpuFrequencyMhz(80);

  Serial.begin(115200);
  delay(300);
  Serial.printf("\n=== GameStream ESP32 Switch 2 BLE Waker (CPU=%u MHz) ===\n",
                (unsigned)getCpuFrequencyMhz());

  esp_efuse_mac_get_default(g_factory_wifi_mac);
  g_device_id = format_mac(g_factory_wifi_mac);
  load_state_from_nvs();
  Serial.printf("[BOOT] DeviceID=%s paired=%d learned=%d\n",
                g_device_id.c_str(), g_paired ? 1 : 0, g_learned ? 1 : 0);

  // Initialize BLE BEFORE Wi-Fi so esp_base_mac_addr_set applies cleanly to BT,
  // with a 500ms settling gap so BLE & Wi-Fi PHY calibration spikes do not overlap.
  init_ble_stack();
  delay(500);
  connect_wifi();

  const char *hdr_keys[] = {"X-Wake-Token"};
  server.collectHeaders(hdr_keys, 1);

  server.on("/", HTTP_GET, handle_status);
  server.on("/status", HTTP_GET, handle_status);
  server.on("/pair", HTTP_POST, handle_pair);
  server.on("/unpair", HTTP_POST, handle_unpair);
  server.on("/learn", HTTP_POST, handle_learn);
  server.on("/learn", HTTP_GET, handle_learn);
  server.on("/config", HTTP_POST, handle_set_manual);
  server.on("/wake", HTTP_POST, handle_wake);
  server.on("/wake", HTTP_GET, handle_wake);
  server.begin();
  Serial.printf("[HTTP] Server listening on port %u\n", HTTP_PORT);
}

void loop() {
  server.handleClient();
  handle_serial_commands();

  uint32_t now = millis();

  // Persist learned BLE wake packet in main loop (safe outside GAP callback) & reboot to apply BT MAC
  if (g_learn_captured) {
    g_learn_captured = false;
    save_state_to_nvs();
    Serial.println("[BLE-LEARN] Saved to NVS! Rebooting in 1s to apply spoofed controller BT MAC...");
    g_reboot_at_ms = now + 1000;
  }

  if (g_reboot_at_ms != 0 && (int32_t)(now - g_reboot_at_ms) >= 0) {
    g_reboot_at_ms = 0;
    ESP.restart();
  }

  if (g_learning && (int32_t)(now - g_learn_stop_at_ms) >= 0) {
    g_learning = false;
    esp_ble_gap_stop_scanning();
    Serial.println("[BLE-LEARN] Scan window ended without capturing wake packet.");
  }

  if (g_waking && !g_adv_start_pending && (int32_t)(now - g_wake_stop_at_ms) >= 0) {
    esp_ble_gap_stop_advertising();
    g_waking = false;
  }

  if (WiFi.status() == WL_CONNECTED) {
    // Handles delayed first connect, Wi-Fi reconnect, and DHCP IP changes automatically.
    ensure_network_services_started();

    // Handle incoming UDP discovery probe packets ("DISCOVER_NS2_WAKER")
    if (g_net_services_started) {
      int pkt_len = udp.parsePacket();
      if (pkt_len > 0) {
        char buf[64];
        int n = udp.read(buf, sizeof(buf) - 1);
        if (n > 0) {
          buf[n] = '\0';
          if (strstr(buf, "DISCOVER") != nullptr) {
            IPAddress rip = udp.remoteIP();
            uint16_t rport = udp.remotePort();
            send_udp_beacon(rip, rport);
            if (rport != DISCOVERY_UDP_PORT) {
              send_udp_beacon(rip, DISCOVERY_UDP_PORT);
            }
          }
        }
      }

      // Periodic UDP broadcast beacon so PicoKVM `./wake` can pair or auto-rediscover DHCP IP
      uint32_t beacon_interval = g_paired ? BEACON_INTERVAL_PAIRED_MS : BEACON_INTERVAL_UNPAIRED_MS;
      if ((now - g_last_beacon_ms) >= beacon_interval) {
        g_last_beacon_ms = now;
        broadcast_udp_beacon();
      }
    }
  } else {
    if (g_net_services_started) {
      Serial.println("[WIFI] Connection lost; stopping UDP/mDNS until reconnected.");
      udp.stop();
      MDNS.end();
      g_net_services_started = false;
      g_last_local_ip = IPAddress(0, 0, 0, 0);
    }
    if (g_wifi_down_since_ms == 0) {
      g_wifi_down_since_ms = now;
      g_last_wifi_retry_ms = now;
    }
    if ((now - g_wifi_down_since_ms) >= WIFI_WATCHDOG_REBOOT_MS) {
      Serial.println("[WIFI] Disconnected >3min; rebooting ESP32 to recover Wi-Fi PHY/driver.");
      delay(100);
      ESP.restart();
    }
    if ((now - g_last_wifi_retry_ms) >= WIFI_RETRY_INTERVAL_MS) {
      g_last_wifi_retry_ms = now;
      Serial.println("[WIFI] Full reconnect attempt (disconnect + factory MAC + WiFi.begin)...");
      WiFi.disconnect(false, false);
      delay(100);
      WiFi.mode(WIFI_STA);
      WiFi.setTxPower(WIFI_POWER_11dBm);
      esp_wifi_set_mac(WIFI_IF_STA, g_factory_wifi_mac);
      WiFi.setHostname("ns2-waker");
      WiFi.setSleep(false);
      WiFi.begin(WIFI_SSID, WIFI_PASSWORD);
    }
  }

  delay(5);
}
