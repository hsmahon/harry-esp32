#include <Arduino.h>
#include <WiFi.h>
#include <algorithm>
#include <atomic>
#include <esp_bt.h>
#include <esp_bt_main.h>
#include <esp_coexist.h>
#include <esp_crc.h>
#include <esp_gap_ble_api.h>
#include <esp_gattc_api.h>
#include <esp_wifi.h>
#include <lwip/etharp.h>
#include <lwip/icmp.h>
#include <lwip/inet_chksum.h>
#include <lwip/sockets.h>
#include <lwip/tcpip.h>

constexpr uint32_t SERIAL_BAUD = 921600;
constexpr size_t CSI_LEN = 128;
constexpr uint32_t RECONNECT_MS = 15000;
constexpr uint32_t HOP_MS = 4000;
constexpr uint32_t LIVE_MS = 100;
constexpr uint32_t HEALTH_MS = 1000;
constexpr uint32_t CSI_PAUSE_US = 1000000;
constexpr uint16_t MAX_RATE_HZ = 500;
constexpr uint16_t START_RATE_HZ = 100;
constexpr uint16_t EASED_RATE_HZ = 20;
constexpr uint16_t RATE_STEP_HZ = 20;
constexpr uint32_t PROBE_MS = 4000;
constexpr uint32_t AIR_HOLD_MS = 60000;
constexpr uint8_t FAILED_CLIMBS = 2;
constexpr uint32_t OPEN_TIMEOUT_MS = 40000;
constexpr uint32_t PAYLOAD_REPEAT_MS = 5000;
constexpr size_t LONGEST_BODY = 160;
constexpr uint32_t EASE_HOLD_MS = 10000;
constexpr uint32_t BUSY_PERCENT = 92;
constexpr uint32_t LOAD_SAMPLE_US = 1013;
constexpr uint32_t MEMORY_RESERVE = 40000;
constexpr uint32_t BLOCK_RESERVE = 20000;
constexpr size_t CSI_QUEUE_SIZE = 32;
constexpr size_t BLE_QUEUE_SIZE = 64;
constexpr size_t WIFI_QUEUE_SIZE = 64;
constexpr uint32_t BLE_REPEAT_MS = 250;
constexpr uint32_t WIFI_REPEAT_MS = 250;
constexpr uint32_t STALE_SIGNAL_MS = 1000;
constexpr uint32_t INSPECT_TIMEOUT_MS = 100000;
constexpr uint32_t RETRY_DELAY_MS = 500;
constexpr uint8_t CONNECT_ATTEMPTS = 3;
constexpr uint32_t CLOSE_TIMEOUT_MS = 5000;
constexpr uint16_t PORTS[] = {22, 23, 53, 80, 139, 443, 445, 554, 631, 1883, 5000, 7000, 8008, 8009, 8080, 8443, 9100, 62078};
constexpr uint8_t HOP_CHANNELS[] = {1, 6, 11};

struct LiveStats {
  uint32_t packets = 0;
  uint32_t mgmt = 0;
  uint32_t data = 0;
  uint32_t ctrl = 0;
  int32_t rssi_sum = 0;
  int8_t max_rssi = -127;
};

struct CsiTiming {
  uint32_t gaps = 0;
  uint64_t sum_us = 0;
  uint64_t sum_squares = 0;
};

struct QueueHealth {
  std::atomic<uint32_t> dropped{0};
  uint32_t peak = 0;
};

struct CsiFrame {
  uint32_t ms;
  uint8_t channel;
  int8_t rssi;
  int8_t noise_floor;
  bool first_word_invalid;
  uint8_t iq[CSI_LEN];
};

struct Signal {
  int8_t average;
  uint16_t readings;
  float spread;
};

struct BleAdvert {
  uint32_t ms;
  uint8_t mac[6];
  Signal signal;
  uint8_t addr_type;
  bool accepts_connections;
  bool has_payload;
  uint8_t payload_length;
  uint8_t payload[ESP_BLE_ADV_DATA_LEN_MAX + ESP_BLE_SCAN_RSP_DATA_LEN_MAX];
};

struct WifiFrame {
  uint32_t ms;
  uint8_t mac[6];
  uint8_t network[6];
  Signal signal;
  uint8_t channel;
  char kind;
  uint8_t standard;
  bool sleepy;
  uint32_t frames;
  uint32_t sent;
  uint32_t received;
};

struct Activity {
  bool used = false;
  uint8_t mac[6] = {};
  uint32_t sent_at = 0;
  uint32_t frames = 0;
  uint32_t sent = 0;
  uint32_t received = 0;
  uint32_t heard_at = 0;
  uint32_t payload_sum = 0;
  uint32_t payload_sent_at = 0;
  int32_t rssi_sum = 0;
  uint32_t rssi_squares = 0;
  uint16_t readings = 0;

  void hear(int8_t rssi, uint32_t now) {
    if (now - heard_at > STALE_SIGNAL_MS || readings == UINT16_MAX) clear_signal();
    heard_at = now;
    rssi_sum += rssi;
    rssi_squares += rssi * rssi;
    readings++;
  }

  Signal take_signal() {
    const float average = static_cast<float>(rssi_sum) / readings;
    const float variance = static_cast<float>(rssi_squares) / readings - average * average;
    const Signal signal = {static_cast<int8_t>(lroundf(average)), readings, sqrtf(std::max(variance, 0.0f))};
    clear_signal();
    return signal;
  }

 private:
  void clear_signal() {
    rssi_sum = 0;
    rssi_squares = 0;
    readings = 0;
  }
};

class RepeatFilter {
 public:
  explicit RepeatFilter(uint32_t interval_ms) : interval_ms_(interval_ms) {}

  Activity* find(const uint8_t* mac) {
    for (Activity& entry : entries_) {
      if (entry.used && memcmp(entry.mac, mac, 6) == 0) return &entry;
    }
    return nullptr;
  }

  Activity& track(const uint8_t* mac, uint32_t now) {
    if (Activity* known = find(mac)) return *known;
    Activity* target = &entries_[0];
    for (Activity& entry : entries_) {
      if (target->used && (!entry.used || now - entry.sent_at > now - target->sent_at)) target = &entry;
    }
    *target = Activity();
    target->used = true;
    target->sent_at = now - interval_ms_;
    memcpy(target->mac, mac, 6);
    return *target;
  }

  bool allow(Activity& entry, uint32_t now) {
    if (now - entry.sent_at < interval_ms_) return false;
    entry.sent_at = now;
    return true;
  }

 private:
  Activity entries_[80];
  uint32_t interval_ms_;
};

static QueueHandle_t csi_queue;
static QueueHandle_t ble_queue;
static QueueHandle_t wifi_queue;
static LiveStats live_stats;
static CsiTiming csi_timing;
static QueueHealth csi_health;
static QueueHealth ble_health;
static QueueHealth wifi_health;
static uint32_t slowest_loop_ms = 0;
static portMUX_TYPE stats_mux = portMUX_INITIALIZER_UNLOCKED;
static RepeatFilter ble_filter(BLE_REPEAT_MS);
static RepeatFilter wifi_filter(WIFI_REPEAT_MS);
static uint8_t router_mac[6];
static String ssid;
static String password;
static uint8_t channel = 1;
static uint32_t connect_started_at = 0;
static volatile bool connected = false;
static volatile bool link_up = false;
enum class NextStep { NONE, CONNECT, PASSIVE };
static NextStep after_scan = NextStep::NONE;
static bool scanning = false;
enum class RateLimit { NONE, BOARD, AIR };
static uint16_t wanted_rate_hz = MAX_RATE_HZ;
static volatile uint16_t rate_hz = START_RATE_HZ;
static RateLimit rate_limit = RateLimit::NONE;
static std::atomic<uint32_t> csi_frames{0};
static TaskHandle_t idle_task[2];
static volatile uint32_t load_samples = 0;
static volatile uint32_t busy_samples[2];

extern "C" bool btInUse() {
  return true;
}

static bool has_elapsed(uint32_t now, uint32_t since, uint32_t limit) {
  return static_cast<int32_t>(now - since) > static_cast<int32_t>(limit);
}

static void enqueue(QueueHandle_t queue, const void* item, QueueHealth& health) {
  if (xQueueSend(queue, item, 0) != pdTRUE) health.dropped++;
}

static void to_hex(const uint8_t* data, size_t length, char* out) {
  constexpr char digits[] = "0123456789abcdef";
  for (size_t i = 0; i < length; i++) {
    out[2 * i] = digits[data[i] >> 4];
    out[2 * i + 1] = digits[data[i] & 0x0f];
  }
  out[2 * length] = '\0';
}

static bool succeeded(const char* step, esp_err_t result) {
  if (result != ESP_OK) Serial.printf("ERROR,%s,%s\n", step, esp_err_to_name(result));
  return result == ESP_OK;
}

static const char* security_name(wifi_auth_mode_t mode) {
  switch (mode) {
    case WIFI_AUTH_OPEN: return "OPEN";
    case WIFI_AUTH_WEP: return "WEP";
    case WIFI_AUTH_WPA_PSK: return "WPA";
    case WIFI_AUTH_WPA2_PSK: return "WPA2";
    case WIFI_AUTH_WPA_WPA2_PSK: return "WPA/2";
    case WIFI_AUTH_WPA2_ENTERPRISE: return "W2-ENT";
    case WIFI_AUTH_WPA3_PSK: return "WPA3";
    case WIFI_AUTH_WPA2_WPA3_PSK: return "WPA2/3";
    case WIFI_AUTH_WAPI_PSK: return "WAPI";
    default: return "?";
  }
}

static const char* failure_name(wl_status_t status) {
  switch (status) {
    case WL_NO_SSID_AVAIL: return "network not found";
    case WL_CONNECT_FAILED: return "connection refused";
    case WL_CONNECTION_LOST: return "connection lost";
    default: return "no connection, check the password";
  }
}

static void IRAM_ATTR on_packet(void* buffer, wifi_promiscuous_pkt_type_t type) {
  const auto* packet = static_cast<wifi_promiscuous_pkt_t*>(buffer);
  const int8_t rssi = packet->rx_ctrl.rssi;
  portENTER_CRITICAL(&stats_mux);
  live_stats.packets++;
  live_stats.rssi_sum += rssi;
  live_stats.max_rssi = std::max(live_stats.max_rssi, rssi);
  if (type == WIFI_PKT_MGMT) live_stats.mgmt++;
  if (type == WIFI_PKT_DATA) live_stats.data++;
  if (type == WIFI_PKT_CTRL) live_stats.ctrl++;
  portEXIT_CRITICAL(&stats_mux);

  if (packet->rx_ctrl.sig_len < 24) return;
  const uint8_t* header = packet->payload;
  const uint8_t frame_type = header[0] & 0xfc;
  const bool is_data = (header[0] & 0x0c) == 0x08;
  WifiFrame frame = {};
  const uint8_t* mac = header + 10;
  const uint8_t* network = header + 16;
  if (frame_type == 0x80) {
    frame.kind = 'B';
  } else if (frame_type == 0x50) {
    frame.kind = 'P';
  } else if (is_data && (header[1] & 0x03) == 0x02) {
    frame.kind = 'D';
    network = mac;
    if (Activity* receiver = wifi_filter.find(header + 4)) receiver->received += packet->rx_ctrl.sig_len;
  } else if (is_data && (header[1] & 0x03) == 0x01) {
    frame.kind = 'C';
    network = header + 4;
  } else {
    return;
  }
  frame.ms = millis();
  if (mac[0] & 0x01) return;
  Activity& activity = wifi_filter.track(mac, frame.ms);
  activity.frames++;
  activity.sent += packet->rx_ctrl.sig_len;
  activity.hear(rssi, frame.ms);
  if (!wifi_filter.allow(activity, frame.ms)) return;
  frame.frames = activity.frames;
  frame.sent = activity.sent;
  frame.received = activity.received;
  activity.frames = activity.sent = activity.received = 0;
  frame.standard = packet->rx_ctrl.sig_mode;
  frame.sleepy = header[1] & 0x10;
  memcpy(frame.mac, mac, sizeof(frame.mac));
  memcpy(frame.network, network, sizeof(frame.network));
  frame.signal = activity.take_signal();
  frame.channel = packet->rx_ctrl.channel;
  enqueue(wifi_queue, &frame, wifi_health);
}

static void time_csi() {
  static uint32_t previous_us = 0;
  const uint32_t now_us = micros();
  const uint32_t gap = now_us - previous_us;
  previous_us = now_us;
  if (gap > CSI_PAUSE_US) return;
  portENTER_CRITICAL(&stats_mux);
  csi_timing.gaps++;
  csi_timing.sum_us += gap;
  csi_timing.sum_squares += static_cast<uint64_t>(gap) * gap;
  portEXIT_CRITICAL(&stats_mux);
}

static void IRAM_ATTR on_csi(void*, wifi_csi_info_t* info) {
  if (info->len < CSI_LEN || memcmp(info->mac, router_mac, sizeof(router_mac)) != 0) return;
  time_csi();
  csi_frames++;
  CsiFrame frame;
  frame.ms = millis();
  frame.channel = info->rx_ctrl.channel;
  frame.rssi = info->rx_ctrl.rssi;
  frame.noise_floor = info->rx_ctrl.noise_floor;
  frame.first_word_invalid = info->first_word_invalid;
  memcpy(frame.iq, info->buf, CSI_LEN);
  enqueue(csi_queue, &frame, csi_health);
}

static void on_advert(esp_ble_gap_cb_param_t::ble_scan_result_evt_param& result) {
  BleAdvert advert = {};
  advert.ms = millis();
  Activity& activity = ble_filter.track(result.bda, advert.ms);
  activity.hear(result.rssi, advert.ms);
  if (!ble_filter.allow(activity, advert.ms)) return;
  memcpy(advert.mac, result.bda, sizeof(advert.mac));
  advert.signal = activity.take_signal();
  advert.addr_type = result.ble_addr_type;
  advert.accepts_connections =
      result.ble_evt_type == ESP_BLE_EVT_CONN_ADV || result.ble_evt_type == ESP_BLE_EVT_CONN_DIR_ADV;
  const size_t length = std::min<size_t>(result.adv_data_len + result.scan_rsp_len, sizeof(advert.payload));
  const uint32_t sum = esp_crc32_le(length, result.ble_adv, length);
  if (sum != activity.payload_sum || advert.ms - activity.payload_sent_at > PAYLOAD_REPEAT_MS) {
    activity.payload_sum = sum;
    activity.payload_sent_at = advert.ms;
    advert.has_payload = true;
    advert.payload_length = length;
    memcpy(advert.payload, result.ble_adv, length);
  }
  enqueue(ble_queue, &advert, ble_health);
}

struct GattService {
  esp_bt_uuid_t uuid;
  uint16_t start;
  uint16_t end;
};

struct GattRead {
  esp_bt_uuid_t uuid;
  uint16_t handle;
};

struct GattSession {
  volatile bool busy = false;
  volatile bool closing = false;
  uint32_t closing_at = 0;
  uint32_t started_at = 0;
  uint8_t mac[6] = {};
  esp_ble_addr_type_t addr_type = BLE_ADDR_TYPE_PUBLIC;
  bool connected = false;
  bool has_linked = false;
  uint8_t attempt = 0;
  volatile uint32_t retry_at = 0;
  uint16_t connection = 0;
  size_t services = 0;
  size_t reads = 0;
  size_t next_read = 0;
  GattService service[24];
  GattRead read[12];
};

static GattSession gatt;
static SemaphoreHandle_t gatt_mutex;

class GattLock {
 public:
  GattLock() { xSemaphoreTakeRecursive(gatt_mutex, portMAX_DELAY); }
  ~GattLock() { xSemaphoreGiveRecursive(gatt_mutex); }
};
static esp_gatt_if_t gatt_interface = ESP_GATT_IF_NONE;

static bool parse_mac(const String& text, uint8_t* mac) {
  if (text.length() != 12) return false;
  for (int i = 0; i < 6; i++) mac[i] = strtoul(text.substring(2 * i, 2 * i + 2).c_str(), nullptr, 16);
  return true;
}

static void uuid_text(const esp_bt_uuid_t& uuid, char* out) {
  if (uuid.len == ESP_UUID_LEN_16) {
    sprintf(out, "%04x", uuid.uuid.uuid16);
    return;
  }
  if (uuid.len == ESP_UUID_LEN_32) {
    sprintf(out, "%08x", uuid.uuid.uuid32);
    return;
  }
  for (int i = 15; i >= 0; i--) {
    out += sprintf(out, "%02x", uuid.uuid.uuid128[i]);
    if (i == 12 || i == 10 || i == 8 || i == 6) *out++ = '-';
  }
  *out = '\0';
}

static void report(const char* kind, const uint8_t* mac, const char* detail) {
  char text[13];
  to_hex(mac, 6, text);
  Serial.printf("%s,%s,%s\n", kind, text, detail);
}

static volatile bool bluetooth_paused = false;
static volatile bool opening = false;
static volatile uint32_t opening_at = 0;

static void resume_scanning() {
  if (!bluetooth_paused && !opening) esp_ble_gap_start_scanning(0);
}

static void release_gatt() {
  gatt.connected = gatt.closing = false;
  gatt.retry_at = 0;
  gatt.busy = false;
  esp_coex_preference_set(ESP_COEX_PREFER_BALANCE);
  resume_scanning();
}

static void finish_gatt(const char* result) {
  if (!gatt.busy || gatt.closing) return;
  report("DONE", gatt.mac, result);
  if (!gatt.connected) {
    release_gatt();
    return;
  }
  gatt.closing = true;
  gatt.closing_at = millis();
  esp_ble_gattc_close(gatt_interface, gatt.connection);
}

static void open_gatt() {
  gatt.attempt++;
  gatt.retry_at = 0;
  gatt.services = gatt.reads = gatt.next_read = 0;
  report("TRYING", gatt.mac, String(gatt.attempt).c_str());
  esp_ble_gap_set_prefer_conn_params(gatt.mac, 24, 40, 0, 600);
  opening = true;
  opening_at = millis();
  if (esp_ble_gattc_open(gatt_interface, gatt.mac, gatt.addr_type, true) != ESP_OK) {
    opening = false;
    finish_gatt("could not start a connection");
  }
}

static void retry_gatt() {
  if (gatt.retry_at) return;
  if (gatt.attempt < CONNECT_ATTEMPTS) {
    gatt.retry_at = millis() + RETRY_DELAY_MS;
  } else if (gatt.has_linked) {
    finish_gatt("it connected but hung up each time. It may only accept its own app");
  } else {
    finish_gatt("no answer after 3 tries. It may be too far away or already connected to a phone");
  }
}

static bool is_basic_info(const esp_bt_uuid_t& uuid) {
  if (uuid.len != ESP_UUID_LEN_16) return false;
  const uint16_t id = uuid.uuid.uuid16;
  return id == 0x2a00 || id == 0x2a19 || id == 0x2a24 || (id >= 0x2a26 && id <= 0x2a29);
}

static void read_next() {
  while (gatt.next_read < gatt.reads) {
    const uint16_t handle = gatt.read[gatt.next_read].handle;
    if (esp_ble_gattc_read_char(gatt_interface, gatt.connection, handle, ESP_GATT_AUTH_REQ_NONE) == ESP_OK) return;
    gatt.next_read++;
  }
  finish_gatt("ok");
}

static void list_characteristics() {
  static esp_gattc_char_elem_t found[16];
  char uuid[40];
  char line[64];
  for (size_t i = 0; i < gatt.services; i++) {
    const GattService& service = gatt.service[i];
    uuid_text(service.uuid, uuid);
    report("SERVICE", gatt.mac, uuid);
    uint16_t count = 16;
    if (esp_ble_gattc_get_all_char(gatt_interface, gatt.connection, service.start, service.end, found, &count, 0) !=
        ESP_GATT_OK) {
      continue;
    }
    for (uint16_t j = 0; j < count; j++) {
      uuid_text(found[j].uuid, uuid);
      snprintf(line, sizeof(line), "%s,%u", uuid, found[j].properties);
      report("CHAR", gatt.mac, line);
      const bool readable = found[j].properties & ESP_GATT_CHAR_PROP_BIT_READ;
      if (readable && is_basic_info(found[j].uuid) && gatt.reads < sizeof(gatt.read) / sizeof(gatt.read[0])) {
        gatt.read[gatt.reads++] = {found[j].uuid, found[j].char_handle};
      }
    }
  }
  read_next();
}

static void on_gatt_event(esp_gattc_cb_event_t event, esp_gatt_if_t interface, esp_ble_gattc_cb_param_t* param) {
  if (event == ESP_GATTC_REG_EVT) {
    gatt_interface = interface;
    return;
  }
  GattLock lock;
  if (event == ESP_GATTC_OPEN_EVT) {
    opening = false;
    const bool opened = param->open.status == ESP_GATT_OK;
    const bool expected = gatt.busy && !gatt.closing && !gatt.connected && memcmp(param->open.remote_bda, gatt.mac, 6) == 0;
    if (!expected) {
      if (opened) esp_ble_gattc_close(interface, param->open.conn_id);
      if (!gatt.busy) resume_scanning();
      return;
    }
    if (!opened) {
      retry_gatt();
      return;
    }
    gatt.retry_at = 0;
    gatt.connected = gatt.has_linked = true;
    gatt.connection = param->open.conn_id;
    report("LINKED", gatt.mac, "");
    esp_ble_gattc_search_service(interface, gatt.connection, nullptr);
    return;
  }
  if (event == ESP_GATTC_DISCONNECT_EVT) {
    if (!gatt.busy || memcmp(param->disconnect.remote_bda, gatt.mac, 6) != 0) return;
    gatt.connected = false;
    if (gatt.closing) {
      release_gatt();
    } else {
      retry_gatt();
    }
    return;
  }
  if (!gatt.busy || gatt.closing || !gatt.connected) return;
  if (event == ESP_GATTC_SEARCH_RES_EVT) {
    if (gatt.services < sizeof(gatt.service) / sizeof(gatt.service[0])) {
      const auto& found = param->search_res;
      gatt.service[gatt.services++] = {found.srvc_id.uuid, found.start_handle, found.end_handle};
    }
  } else if (event == ESP_GATTC_SEARCH_CMPL_EVT) {
    if (param->search_cmpl.status == ESP_GATT_OK) {
      list_characteristics();
    } else {
      finish_gatt("connected, but would not list services");
    }
  } else if (event == ESP_GATTC_READ_CHAR_EVT) {
    if (param->read.status == ESP_GATT_OK && gatt.next_read < gatt.reads) {
      char line[176];
      uuid_text(gatt.read[gatt.next_read].uuid, line);
      const size_t used = strlen(line);
      line[used] = ',';
      to_hex(param->read.value, std::min<size_t>(param->read.value_len, 64), line + used + 1);
      report("VALUE", gatt.mac, line);
    }
    gatt.next_read++;
    read_next();
  }
}

static void inspect_bluetooth(const String& mac, int addr_type) {
  uint8_t address[6];
  if (!parse_mac(mac, address)) return;
  GattLock lock;
  if (bluetooth_paused) {
    report("DONE", address, "Bluetooth is paused");
    return;
  }
  if (opening && !gatt.busy) {
    report("DONE", address, "still ending the last connection, try again in 30 seconds");
    return;
  }
  if (gatt.busy) {
    if (!gatt.closing && memcmp(address, gatt.mac, 6) == 0) return;
    report("DONE", address, "busy with another device, try again shortly");
    return;
  }
  memcpy(gatt.mac, address, sizeof(gatt.mac));
  gatt.addr_type = static_cast<esp_ble_addr_type_t>(addr_type);
  gatt.connected = gatt.has_linked = gatt.closing = false;
  gatt.attempt = 0;
  gatt.retry_at = 0;
  gatt.started_at = millis();
  gatt.busy = true;
  esp_coex_preference_set(ESP_COEX_PREFER_BT);
  if (esp_ble_gap_stop_scanning() != ESP_OK) finish_gatt("could not pause scanning");
}

static void pause_bluetooth(bool pause) {
  GattLock lock;
  if (pause != bluetooth_paused) {
    bluetooth_paused = pause;
    if (pause && gatt.busy) {
      finish_gatt("Bluetooth was paused");
    } else if (pause) {
      esp_ble_gap_stop_scanning();
    } else if (!gatt.busy) {
      resume_scanning();
    }
  }
  Serial.printf("EVENT,BLUETOOTH,%s\n", pause ? "OFF" : "ON");
}

static void watch_gatt(uint32_t now) {
  GattLock lock;
  if (!gatt.busy) {
    if (opening && has_elapsed(now, opening_at, OPEN_TIMEOUT_MS)) {
      opening = false;
      resume_scanning();
    }
    return;
  }
  if (gatt.closing) {
    if (has_elapsed(now, gatt.closing_at, CLOSE_TIMEOUT_MS)) release_gatt();
  } else if (has_elapsed(now, gatt.started_at, INSPECT_TIMEOUT_MS)) {
    finish_gatt("no answer. It may be too far away or already connected to a phone");
  } else if (gatt.retry_at && static_cast<int32_t>(now - gatt.retry_at) >= 0) {
    open_gatt();
  }
}

struct HostSearch {
  volatile bool busy = false;
  uint8_t mac[6] = {};
  bool is_router = false;
  uint32_t first_host = 0;
  volatile uint32_t found_ip = 0;
};

static HostSearch host;

static bool is_host(const uint8_t* mac) {
  if (!host.is_router) return memcmp(mac, host.mac, 6) == 0;
  return (mac[0] | 0x02) == (host.mac[0] | 0x02) && memcmp(mac + 1, host.mac + 1, 4) == 0;
}

static void arp_step(void* context) {
  const uint32_t offset = reinterpret_cast<uint32_t>(context);
  for (size_t i = 0; i < ARP_TABLE_SIZE; i++) {
    ip4_addr_t* ip;
    netif* interface;
    eth_addr* mac;
    if (etharp_get_entry(i, &ip, &interface, &mac) && is_host(mac->addr)) host.found_ip = ip->addr;
  }
  for (uint32_t i = offset; i < offset + 6 && i < 255 && !host.found_ip && netif_default; i++) {
    ip4_addr_t ip;
    ip.addr = lwip_htonl(host.first_host + i);
    etharp_request(netif_default, &ip);
  }
}

static void check_ports(uint32_t address) {
  constexpr size_t BATCH = 4;
  constexpr size_t COUNT = sizeof(PORTS) / sizeof(PORTS[0]);
  for (size_t start = 0; start < COUNT; start += BATCH) {
    const size_t size = std::min(BATCH, COUNT - start);
    int sockets[BATCH];
    for (size_t i = 0; i < size; i++) {
      sockaddr_in target = {};
      target.sin_family = AF_INET;
      target.sin_addr.s_addr = address;
      target.sin_port = lwip_htons(PORTS[start + i]);
      sockets[i] = lwip_socket(AF_INET, SOCK_STREAM, 0);
      if (sockets[i] < 0) continue;
      lwip_fcntl(sockets[i], F_SETFL, O_NONBLOCK);
      lwip_connect(sockets[i], reinterpret_cast<sockaddr*>(&target), sizeof(target));
    }
    vTaskDelay(pdMS_TO_TICKS(700));
    for (size_t i = 0; i < size; i++) {
      if (sockets[i] < 0) continue;
      fd_set writable;
      FD_ZERO(&writable);
      FD_SET(sockets[i], &writable);
      timeval now = {};
      int error = 1;
      socklen_t length = sizeof(error);
      if (lwip_select(sockets[i] + 1, nullptr, &writable, nullptr, &now) > 0) {
        lwip_getsockopt(sockets[i], SOL_SOCKET, SO_ERROR, &error, &length);
      }
      if (error == 0) report("PORT", host.mac, String(PORTS[start + i]).c_str());
      lwip_close(sockets[i]);
    }
  }
}

static uint8_t network_buffer[3072];

static void report_detail(const char* name, const char* value) {
  char text[128];
  size_t length = snprintf(text, sizeof(text), "%s,", name);
  const size_t start = length;
  for (; *value && length < sizeof(text) - 1; value++) {
    const bool printable = static_cast<uint8_t>(*value) >= 0x20 && *value != 0x7f;
    if (printable && (length > start || *value != ' ')) text[length++] = *value;
  }
  text[length] = '\0';
  if (length > start) report("INFO", host.mac, text);
}

static int read_name(const uint8_t* message, int size, int at, char* out, size_t capacity) {
  int end = -1;
  size_t length = 0;
  for (int steps = 0; steps < 64 && at < size; steps++) {
    const uint8_t count = message[at];
    if (count == 0) {
      out[length] = '\0';
      return end < 0 ? at + 1 : end;
    }
    if ((count & 0xc0) == 0xc0) {
      if (at + 1 >= size) return -1;
      if (end < 0) end = at + 2;
      at = (count & 0x3f) << 8 | message[at + 1];
      continue;
    }
    if (at + 1 + count > size || length + count + 2 > capacity) return -1;
    if (length) out[length++] = '.';
    memcpy(out + length, message + at + 1, count);
    length += count;
    at += count + 1;
  }
  return -1;
}

static int ask_names(uint32_t server, uint16_t port, const char* question, char (*names)[64], int capacity) {
  uint8_t* message = network_buffer;
  memset(message, 0, 12);
  message[1] = 0x51;
  message[2] = port == 53 ? 1 : 0;
  message[5] = 1;
  size_t size = 12;
  while (*question) {
    const size_t length = strcspn(question, ".");
    message[size++] = length;
    memcpy(message + size, question, length);
    size += length;
    question += length + (question[length] == '.');
  }
  const uint8_t tail[] = {0, 0, 12, static_cast<uint8_t>(port == 53 ? 0 : 0x80), 1};
  memcpy(message + size, tail, sizeof(tail));
  size += sizeof(tail);

  const int sock = lwip_socket(AF_INET, SOCK_DGRAM, 0);
  if (sock < 0) return 0;
  sockaddr_in target = {};
  target.sin_family = AF_INET;
  target.sin_addr.s_addr = server;
  target.sin_port = lwip_htons(port);
  timeval wait = {1, 0};
  lwip_setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &wait, sizeof(wait));
  lwip_sendto(sock, message, size, 0, reinterpret_cast<sockaddr*>(&target), sizeof(target));
  const int received = lwip_recv(sock, message, sizeof(network_buffer), 0);
  lwip_close(sock);
  if (received < 12) return 0;

  char name[64];
  int at = 12;
  for (int i = message[4] << 8 | message[5]; i > 0 && at > 0; i--) {
    at = read_name(message, received, at, name, sizeof(name));
    if (at > 0) at += 4;
  }
  int found = 0;
  for (int i = message[6] << 8 | message[7]; i > 0 && at > 0 && found < capacity; i--) {
    at = read_name(message, received, at, name, sizeof(name));
    if (at < 0 || at + 10 > received) break;
    const uint16_t type = message[at] << 8 | message[at + 1];
    const int length = message[at + 8] << 8 | message[at + 9];
    at += 10;
    if (type == 12 && read_name(message, received, at, names[found], sizeof(names[found])) > 0) found++;
    at += length;
  }
  return found;
}

static void find_names() {
  static char names[6][64];
  static char instance[1][64];
  const uint32_t ip = host.found_ip;
  const uint8_t* part = reinterpret_cast<const uint8_t*>(&ip);
  char question[48];
  snprintf(question, sizeof(question), "%u.%u.%u.%u.in-addr.arpa", part[3], part[2], part[1], part[0]);
  if (ask_names(static_cast<uint32_t>(WiFi.dnsIP()), 53, question, names, 1)) report_detail("Hostname", names[0]);
  if (ask_names(ip, 5353, question, names, 1)) report_detail("Local name", names[0]);
  const int services = ask_names(ip, 5353, "_services._dns-sd._udp.local", names, 6);
  for (int i = 0; i < services; i++) {
    report_detail("Announces", names[i]);
    if (!ask_names(ip, 5353, names[i], instance, 1)) continue;
    if (char* suffix = strstr(instance[0], "._")) *suffix = '\0';
    report_detail("Called", instance[0]);
  }
}

static const char* http_get(uint32_t address, uint16_t port, const char* path) {
  const int sock = lwip_socket(AF_INET, SOCK_STREAM, 0);
  if (sock < 0) return nullptr;
  sockaddr_in target = {};
  target.sin_family = AF_INET;
  target.sin_addr.s_addr = address;
  target.sin_port = lwip_htons(port);
  lwip_fcntl(sock, F_SETFL, O_NONBLOCK);
  lwip_connect(sock, reinterpret_cast<sockaddr*>(&target), sizeof(target));
  fd_set writable;
  FD_ZERO(&writable);
  FD_SET(sock, &writable);
  timeval wait = {1, 0};
  size_t size = 0;
  if (lwip_select(sock + 1, nullptr, &writable, nullptr, &wait) > 0) {
    lwip_fcntl(sock, F_SETFL, 0);
    lwip_setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &wait, sizeof(wait));
    const String request = String("GET ") + path + " HTTP/1.0\r\nHost: " + IPAddress(address).toString() +
                           "\r\nConnection: close\r\n\r\n";
    lwip_send(sock, request.c_str(), request.length(), 0);
    while (size < sizeof(network_buffer) - 1) {
      const int received = lwip_recv(sock, network_buffer + size, sizeof(network_buffer) - 1 - size, 0);
      if (received <= 0) break;
      size += received;
    }
  }
  lwip_close(sock);
  network_buffer[size] = '\0';
  return size ? reinterpret_cast<const char*>(network_buffer) : nullptr;
}

static String text_between(const char* text, const char* open, const char* close) {
  const char* start = strcasestr(text, open);
  if (!start) return String();
  start += strlen(open);
  const char* end = strcasestr(start, close);
  if (!end) return String();
  String found;
  for (; start < end && found.length() < 90; start++) found += *start;
  found.trim();
  return found;
}

static void describe_upnp() {
  const int sock = lwip_socket(AF_INET, SOCK_DGRAM, 0);
  if (sock < 0) return;
  sockaddr_in target = {};
  target.sin_family = AF_INET;
  target.sin_addr.s_addr = host.found_ip;
  target.sin_port = lwip_htons(1900);
  timeval wait = {1, 500000};
  lwip_setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &wait, sizeof(wait));
  const char* search =
      "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: upnp:rootdevice\r\n\r\n";
  lwip_sendto(sock, search, strlen(search), 0, reinterpret_cast<sockaddr*>(&target), sizeof(target));
  const int received = lwip_recv(sock, network_buffer, sizeof(network_buffer) - 1, 0);
  lwip_close(sock);
  if (received <= 0) return;
  network_buffer[received] = '\0';
  const char* reply = reinterpret_cast<const char*>(network_buffer);
  const String server = text_between(reply, "\nserver:", "\r");
  const String location = text_between(reply, "\nlocation:", "\r");
  report_detail("Software", server.c_str());
  const String prefix = "http://" + IPAddress(host.found_ip).toString() + ":";
  if (!location.startsWith(prefix)) return;
  const int slash = location.indexOf('/', prefix.length());
  const int port = location.substring(prefix.length(), slash).toInt();
  const char* page = http_get(host.found_ip, port, slash < 0 ? "/" : location.substring(slash).c_str());
  if (!page) return;
  report_detail("Called", text_between(page, "<friendlyName>", "</").c_str());
  report_detail("Made by", text_between(page, "<manufacturer>", "</").c_str());
  report_detail("Model", text_between(page, "<modelName>", "</").c_str());
  report_detail("Model number", text_between(page, "<modelNumber>", "</").c_str());
}

static void describe_web_page() {
  const char* page = http_get(host.found_ip, 80, "/");
  if (!page) return;
  report_detail("Web server", text_between(page, "\nserver:", "\r").c_str());
  report_detail("Web page", text_between(page, "<title>", "</title>").c_str());
}

static void host_task(void*) {
  host.first_host = lwip_ntohl(static_cast<uint32_t>(WiFi.localIP())) & 0xffffff00;
  for (int pass = 0; pass < 3 && !host.found_ip; pass++) {
    for (uint32_t offset = 1; offset < 255 && !host.found_ip; offset += 6) {
      tcpip_callback(arp_step, reinterpret_cast<void*>(offset));
      vTaskDelay(pdMS_TO_TICKS(80));
    }
  }
  if (!host.found_ip && host.is_router && memcmp(host.mac, router_mac, 6) == 0) {
    host.found_ip = static_cast<uint32_t>(WiFi.gatewayIP());
    report_detail("Note", "Showing the network's main router, which may be a separate box");
  }
  if (host.found_ip) {
    report("HOST", host.mac, IPAddress(host.found_ip).toString().c_str());
    find_names();
    describe_upnp();
    describe_web_page();
    check_ports(host.found_ip);
    report("DONE", host.mac, "ok");
  } else {
    report("DONE", host.mac, "did not answer on this network");
  }
  host.busy = false;
  vTaskDelete(nullptr);
}

static void inspect_wifi(const String& mac, bool is_router) {
  uint8_t address[6];
  if (!parse_mac(mac, address)) return;
  if (host.busy || !connected) {
    report("DONE", address, connected ? "busy with another device, try again shortly" : "the ESP32 is not on Wi-Fi");
    return;
  }
  memcpy(host.mac, address, sizeof(host.mac));
  host.is_router = is_router;
  host.found_ip = 0;
  host.busy = true;
  if (xTaskCreatePinnedToCore(host_task, "host", 8192, nullptr, 1, nullptr, 1) != pdPASS) {
    report("DONE", address, "not enough memory");
    host.busy = false;
  }
}

static void on_ble_event(esp_gap_ble_cb_event_t event, esp_ble_gap_cb_param_t* param) {
  if (event == ESP_GAP_BLE_SCAN_PARAM_SET_COMPLETE_EVT) {
    resume_scanning();
  } else if (event == ESP_GAP_BLE_SCAN_RESULT_EVT) {
    if (param->scan_rst.search_evt == ESP_GAP_SEARCH_INQ_RES_EVT) on_advert(param->scan_rst);
    if (param->scan_rst.search_evt == ESP_GAP_SEARCH_INQ_CMPL_EVT && !gatt.busy) resume_scanning();
  } else if (event == ESP_GAP_BLE_SCAN_STOP_COMPLETE_EVT) {
    GattLock lock;
    if (gatt.busy && !gatt.closing && gatt.attempt == 0) open_gatt();
  }
}

static void start_ble() {
  esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT);
  esp_bt_controller_config_t config = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
  config.mode = ESP_BT_MODE_BLE;
  esp_ble_scan_params_t scan = {};
  scan.scan_type = BLE_SCAN_TYPE_ACTIVE;
  scan.own_addr_type = BLE_ADDR_TYPE_PUBLIC;
  scan.scan_filter_policy = BLE_SCAN_FILTER_ALLOW_ALL;
  scan.scan_interval = 0x60;
  scan.scan_window = 0x60;
  scan.scan_duplicate = BLE_SCAN_DUPLICATE_DISABLE;
  succeeded("ble init", esp_bt_controller_init(&config)) &&
      succeeded("ble enable", esp_bt_controller_enable(ESP_BT_MODE_BLE)) &&
      succeeded("bluedroid init", esp_bluedroid_init()) &&
      succeeded("bluedroid enable", esp_bluedroid_enable()) &&
      succeeded("ble callback", esp_ble_gap_register_callback(on_ble_event)) &&
      succeeded("gatt callback", esp_ble_gattc_register_callback(on_gatt_event)) &&
      succeeded("gatt register", esp_ble_gattc_app_register(0)) &&
      succeeded("ble scan", esp_ble_gap_set_scan_params(&scan));
}

static void start_monitor() {
  wifi_promiscuous_filter_t filter = {};
  filter.filter_mask = WIFI_PROMIS_FILTER_MASK_MGMT | WIFI_PROMIS_FILTER_MASK_CTRL | WIFI_PROMIS_FILTER_MASK_DATA;
  esp_wifi_set_promiscuous_filter(&filter);
  esp_wifi_set_promiscuous_rx_cb(on_packet);
  succeeded("monitor", esp_wifi_set_promiscuous(true));
  if (!connected) {
    esp_wifi_set_channel(channel, WIFI_SECOND_CHAN_NONE);
    return;
  }
  wifi_csi_config_t config = {};
  config.lltf_en = true;
  config.ltf_merge_en = true;
  config.channel_filter_en = true;
  succeeded("csi config", esp_wifi_set_csi_config(&config)) &&
      succeeded("csi callback", esp_wifi_set_csi_rx_cb(on_csi, nullptr)) &&
      succeeded("csi enable", esp_wifi_set_csi(true));
}

static void stop_monitor() {
  esp_wifi_set_csi(false);
  esp_wifi_set_promiscuous(false);
}

static void connect_wifi() {
  if (scanning) {
    after_scan = NextStep::CONNECT;
    return;
  }
  stop_monitor();
  connected = false;
  WiFi.disconnect(false);
  delay(100);
  link_up = false;
  WiFi.begin(ssid.c_str(), password.c_str());
  if (WiFi.status() == WL_CONNECTED && !link_up) esp_wifi_connect();
  connect_started_at = millis();
  Serial.printf("EVENT,CONNECTING,%s\n", ssid.c_str());
}

static void go_passive() {
  ssid = "";
  password = "";
  connected = false;
  if (scanning) {
    after_scan = NextStep::PASSIVE;
    return;
  }
  stop_monitor();
  WiFi.disconnect(false);
  delay(100);
  link_up = false;
  start_monitor();
  Serial.println("EVENT,PASSIVE");
}

static void scan_routers() {
  if (scanning) return;
  stop_monitor();
  scanning = WiFi.scanNetworks(true, true) == WIFI_SCAN_RUNNING;
  if (scanning) return;
  Serial.println("ERROR,the Wi-Fi scan could not start, try again in a moment");
  if (connected || !ssid.length()) start_monitor();
}

static void collect_scan() {
  if (!scanning) return;
  const int count = WiFi.scanComplete();
  if (count == WIFI_SCAN_RUNNING) return;
  scanning = false;
  if (count >= 0) {
    Serial.printf("SCAN,%d\n", count);
  } else {
    esp_wifi_scan_stop();
    Serial.println("ERROR,the Wi-Fi scan failed");
  }
  for (int i = 0; i < count; i++) {
    String name = WiFi.SSID(i);
    name.replace("\n", " ");
    name.replace("\r", " ");
    Serial.printf("AP,%s,%d,%d,%s,%s\n", WiFi.BSSIDstr(i).c_str(), WiFi.channel(i), WiFi.RSSI(i),
                  security_name(WiFi.encryptionType(i)), name.c_str());
  }
  WiFi.scanDelete();
  const NextStep next = after_scan;
  after_scan = NextStep::NONE;
  if (next == NextStep::CONNECT) {
    connect_wifi();
  } else if (next == NextStep::PASSIVE) {
    go_passive();
  } else {
    start_monitor();
  }
}

static void update_connection(uint32_t now) {
  if (scanning || !ssid.length()) return;
  wifi_ap_record_t router;
  if (link_up && !connected) {
    if (esp_wifi_sta_get_ap_info(&router) != ESP_OK) return;
    memcpy(router_mac, router.bssid, sizeof(router_mac));
    channel = router.primary;
    connected = true;
    start_monitor();
    Serial.printf("EVENT,CONNECTED,%s,%s\n", WiFi.localIP().toString().c_str(), ssid.c_str());
  } else if (!link_up && (connected || has_elapsed(now, connect_started_at, RECONNECT_MS))) {
    Serial.printf("EVENT,FAILED,%s\n", connected ? "connection lost" : failure_name(WiFi.status()));
    connect_wifi();
  }
}

static void hop_channel(uint32_t now) {
  static uint32_t hopped_at = 0;
  static size_t index = 0;
  if (scanning || ssid.length() || now - hopped_at < HOP_MS) return;
  hopped_at = now;
  index = (index + 1) % (sizeof(HOP_CHANNELS) / sizeof(HOP_CHANNELS[0]));
  channel = HOP_CHANNELS[index];
  esp_wifi_set_channel(channel, WIFI_SECOND_CHAN_NONE);
}

static void IRAM_ATTR sample_load() {
  load_samples++;
  for (int core = 0; core < 2; core++) {
    if (xTaskGetCurrentTaskHandleForCPU(core) != idle_task[core]) busy_samples[core]++;
  }
}

static void start_load_meter() {
  for (int core = 0; core < 2; core++) idle_task[core] = xTaskGetIdleTaskHandleForCPU(core);
  hw_timer_t* timer = timerBegin(0, 80, true);
  timerAttachInterrupt(timer, sample_load, false);
  timerAlarmWrite(timer, LOAD_SAMPLE_US, true);
  timerAlarmEnable(timer);
}

static void measure_load(uint32_t (&load)[2]) {
  static uint32_t last_samples = 0;
  static uint32_t last_busy[2];
  const uint32_t samples = load_samples;
  const uint32_t taken = std::max<uint32_t>(samples - last_samples, 1);
  last_samples = samples;
  for (int core = 0; core < 2; core++) {
    const uint32_t busy = busy_samples[core];
    load[core] = std::min<uint32_t>(100 * (busy - last_busy[core]) / taken, 100);
    last_busy[core] = busy;
  }
}

struct Governor {
  uint32_t hold_started = 0;
  uint32_t hold_ms = 0;
  uint32_t last_dropped = 0;
  uint32_t probe_started = 0;
  uint32_t probe_frames = 0;
  uint32_t last_delivered = 0;
  uint16_t climbed = 0;
  uint8_t failed_climbs = 0;
  bool paused = false;

  void restart_probe(uint32_t now) {
    probe_started = now;
    probe_frames = csi_frames;
    climbed = 0;
  }

  void ease(uint32_t now, uint16_t rate, RateLimit reason, uint32_t hold) {
    rate_hz = std::min(wanted_rate_hz, std::max(EASED_RATE_HZ, rate));
    rate_limit = reason;
    hold_started = now;
    hold_ms = hold;
    restart_probe(now);
  }

  void change_wanted(uint16_t rate) {
    wanted_rate_hz = rate;
    failed_climbs = 0;
    ease(millis(), rate_hz - climbed, RateLimit::NONE, 0);
  }

  void run(uint32_t now, uint32_t load) {
    const uint32_t dropped = csi_health.dropped + ble_health.dropped + wifi_health.dropped;
    const bool strained = dropped != last_dropped || csi_health.peak > CSI_QUEUE_SIZE * 3 / 4 || load > BUSY_PERCENT ||
                          ESP.getFreeHeap() < MEMORY_RESERVE || ESP.getMaxAllocHeap() < BLOCK_RESERVE;
    last_dropped = dropped;
    if (now - hold_started >= hold_ms) hold_ms = 0;
    if (!connected) {
      paused = true;
      failed_climbs = 0;
      ease(now, START_RATE_HZ, RateLimit::NONE, 0);
      return;
    }
    if (strained) {
      ease(now, rate_hz * 3 / 4, RateLimit::BOARD, EASE_HOLD_MS);
      return;
    }
    const bool is_busy = gatt.busy || scanning;
    if (paused || is_busy) {
      paused = is_busy;
      rate_hz = rate_hz - climbed;
      restart_probe(now);
      return;
    }
    if (now - probe_started < PROBE_MS) return;
    const uint32_t delivered = 1000 * (csi_frames - probe_frames) / (now - probe_started);
    if (climbed && delivered < last_delivered + climbed / 4) {
      const bool is_full = ++failed_climbs >= FAILED_CLIMBS;
      if (is_full) failed_climbs = 0;
      ease(now, rate_hz - climbed, is_full ? RateLimit::AIR : rate_limit, is_full ? AIR_HOLD_MS : 0);
      return;
    }
    if (climbed) failed_climbs = 0;
    last_delivered = delivered;
    restart_probe(now);
    if (hold_ms || rate_hz >= wanted_rate_hz) return;
    climbed = std::min<uint16_t>(RATE_STEP_HZ, wanted_rate_hz - rate_hz);
    rate_hz = rate_hz + climbed;
    rate_limit = RateLimit::NONE;
  }
};

static Governor governor;

static void ping_task(void*) {
  struct {
    icmp_echo_hdr header;
    uint8_t payload[32];
  } packet = {};
  ICMPH_TYPE_SET(&packet.header, ICMP_ECHO);
  sockaddr_in router = {};
  router.sin_family = AF_INET;
  const int sock = lwip_socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
  TickType_t woke_at = xTaskGetTickCount();
  uint32_t wait_us = 0;
  for (uint16_t seq = 0;; seq++) {
    if (connected && !gatt.busy) {
      router.sin_addr.s_addr = static_cast<uint32_t>(WiFi.gatewayIP());
      packet.header.seqno = lwip_htons(seq);
      packet.header.chksum = 0;
      packet.header.chksum = inet_chksum(&packet, sizeof(packet));
      lwip_sendto(sock, &packet, sizeof(packet), 0, reinterpret_cast<sockaddr*>(&router), sizeof(router));
    }
    wait_us += 1000000 / rate_hz;
    if (xTaskGetTickCount() - woke_at > pdMS_TO_TICKS(50)) woke_at = xTaskGetTickCount();
    vTaskDelayUntil(&woke_at, pdMS_TO_TICKS(wait_us / 1000));
    wait_us %= 1000;
  }
}

static void handle_command(const String& command) {
  if (command.startsWith("WIFI\t")) {
    const int split = command.indexOf('\t', 5);
    if (split < 0) return;
    ssid = command.substring(5, split);
    password = command.substring(split + 1);
    connect_wifi();
  } else if (command.startsWith("RATE ")) {
    governor.change_wanted(constrain(command.substring(5).toInt(), 1, MAX_RATE_HZ));
  } else if (command.startsWith("INSPECT BLE ")) {
    governor.paused = true;
    inspect_bluetooth(command.substring(12, 24), command.substring(25).toInt());
  } else if (command.startsWith("INSPECT WIFI ")) {
    inspect_wifi(command.substring(13, 25), command.endsWith(" router"));
  } else if (command == "BLE ON" || command == "BLE OFF") {
    const bool resumes = bluetooth_paused && command == "BLE ON";
    pause_bluetooth(command == "BLE OFF");
    governor.change_wanted(wanted_rate_hz);
    if (resumes && rate_hz > START_RATE_HZ) rate_hz = START_RATE_HZ;
  } else if (command == "SCAN") {
    governor.paused = true;
    scan_routers();
  } else if (command == "PASSIVE") {
    go_passive();
  }
}

static void read_commands() {
  static String line;
  while (Serial.available()) {
    const char c = Serial.read();
    if (c == '\n') {
      handle_command(line);
      line = "";
    } else if (c != '\r' && line.length() < 255) {
      line += c;
    }
  }
}

static void send_live(uint32_t now) {
  static uint32_t sent_at = 0;
  if (now - sent_at < LIVE_MS) return;
  sent_at = now;
  portENTER_CRITICAL(&stats_mux);
  const LiveStats stats = live_stats;
  live_stats = LiveStats();
  portEXIT_CRITICAL(&stats_mux);
  const int average = stats.packets ? stats.rssi_sum / static_cast<int32_t>(stats.packets) : -127;
  Serial.printf("LIVE,%u,%u,%u,%d,%d,%d,%u,%u,%u\n", now, channel, stats.packets, average, stats.max_rssi,
                connected ? WiFi.RSSI() : -127, stats.mgmt, stats.data, stats.ctrl);
}

static const char* reset_name(esp_reset_reason_t reason) {
  switch (reason) {
    case ESP_RST_POWERON: return "power on";
    case ESP_RST_EXT: return "reset pin";
    case ESP_RST_SW: return "software";
    case ESP_RST_PANIC: return "crash";
    case ESP_RST_INT_WDT:
    case ESP_RST_TASK_WDT:
    case ESP_RST_WDT: return "watchdog";
    case ESP_RST_BROWNOUT: return "low voltage";
    default: return "unknown";
  }
}

static void send_health(uint32_t now) {
  static uint32_t sent_at = 0;
  if (now - sent_at < HEALTH_MS) return;
  sent_at = now;
  portENTER_CRITICAL(&stats_mux);
  const CsiTiming timing = csi_timing;
  csi_timing = CsiTiming();
  portEXIT_CRITICAL(&stats_mux);
  uint32_t load[2];
  measure_load(load);
  const double gap = timing.gaps ? static_cast<double>(timing.sum_us) / timing.gaps : 0;
  const double variance = timing.gaps ? static_cast<double>(timing.sum_squares) / timing.gaps - gap * gap : 0;
  Serial.printf("HEALTH,%u,%.1f,%s,%u,%u,%u,%u,%u,%u,%u,%.0f,%.0f,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%u,%d\n", now, temperatureRead(),
                reset_name(esp_reset_reason()), ESP.getCpuFreqMHz(), ESP.getFreeHeap(), ESP.getMinFreeHeap(),
                ESP.getMaxAllocHeap(), ESP.getHeapSize(), slowest_loop_ms, uxTaskGetStackHighWaterMark(nullptr), gap,
                sqrt(std::max(variance, 0.0)), csi_health.peak, CSI_QUEUE_SIZE, csi_health.dropped.load(),
                ble_health.peak, BLE_QUEUE_SIZE, ble_health.dropped.load(), wifi_health.peak, WIFI_QUEUE_SIZE,
                wifi_health.dropped.load(), load[0], load[1], rate_hz,
                static_cast<int>(rate_limit));
  governor.run(now, std::max(load[0], load[1]));
  csi_health.peak = ble_health.peak = wifi_health.peak = slowest_loop_ms = 0;
}

class Frame {
 public:
  explicit Frame(uint8_t kind) { add(kind); }

  template <typename T>
  void add(T value) {
    add_bytes(&value, sizeof(value));
  }

  void add_bytes(const void* data, size_t length) {
    if (length_ + length > LONGEST_BODY) return;
    memcpy(body_ + length_, data, length);
    length_ += length;
  }

  void send() {
    const uint16_t sum = esp_crc16_le(0, body_, length_);
    memcpy(body_ + length_, &sum, sizeof(sum));
    length_ += sizeof(sum);
    uint8_t wire[LONGEST_BODY + 5];
    size_t size = 0;
    wire[size++] = 0;
    size_t code_at = size++;
    for (size_t i = 0; i < length_; i++) {
      if (body_[i]) {
        wire[size++] = body_[i];
      } else {
        wire[code_at] = size - code_at;
        code_at = size++;
      }
    }
    wire[code_at] = size - code_at;
    wire[size++] = 0;
    Serial.write(wire, size);
  }

 private:
  uint8_t body_[LONGEST_BODY + 2];
  size_t length_ = 0;
};

static void send_csi(const CsiFrame& csi) {
  Frame frame(1);
  frame.add(csi.ms);
  frame.add(csi.channel);
  frame.add(csi.rssi);
  frame.add(csi.noise_floor);
  frame.add<uint8_t>(csi.first_word_invalid);
  frame.add_bytes(csi.iq + 2, 2 * 26);
  frame.add_bytes(csi.iq + 2 * 38, 2 * 26);
  frame.send();
}

static void send_advert(const BleAdvert& ble) {
  Frame frame(2);
  frame.add_bytes(ble.mac, sizeof(ble.mac));
  frame.add(ble.signal.average);
  frame.add(ble.signal.readings);
  frame.add<uint8_t>(std::min(lroundf(ble.signal.spread * 4), 255L));
  frame.add(ble.addr_type);
  frame.add<uint8_t>(ble.accepts_connections | ble.has_payload << 1);
  frame.add_bytes(ble.payload, ble.payload_length);
  frame.send();
}

static uint32_t note_depth(QueueHandle_t queue, QueueHealth& health) {
  const uint32_t waiting = uxQueueMessagesWaiting(queue);
  health.peak = std::max(health.peak, waiting);
  return waiting;
}

static void send_queued() {
  char mac[13];
  CsiFrame csi;
  for (uint32_t left = note_depth(csi_queue, csi_health); left && xQueueReceive(csi_queue, &csi, 0); left--) {
    send_csi(csi);
  }
  BleAdvert ble;
  for (uint32_t left = note_depth(ble_queue, ble_health); left && xQueueReceive(ble_queue, &ble, 0); left--) {
    send_advert(ble);
  }
  WifiFrame wifi;
  for (uint32_t left = note_depth(wifi_queue, wifi_health); left && xQueueReceive(wifi_queue, &wifi, 0); left--) {
    char network[13];
    to_hex(wifi.mac, sizeof(wifi.mac), mac);
    to_hex(wifi.network, sizeof(wifi.network), network);
    Serial.printf("WDEV,%u,%s,%d,%u,%c,%s,%u,%u,%u,%u,%d,%u,%.1f\n", wifi.ms, mac, wifi.signal.average, wifi.channel, wifi.kind, network,
                  wifi.frames, wifi.sent, wifi.received, wifi.standard, wifi.sleepy, wifi.signal.readings, wifi.signal.spread);
  }
}

void setup() {
  Serial.setRxBufferSize(1024);
  Serial.setTxBufferSize(4096);
  Serial.begin(SERIAL_BAUD);
  gatt_mutex = xSemaphoreCreateRecursiveMutex();
  csi_queue = xQueueCreate(CSI_QUEUE_SIZE, sizeof(CsiFrame));
  ble_queue = xQueueCreate(BLE_QUEUE_SIZE, sizeof(BleAdvert));
  wifi_queue = xQueueCreate(WIFI_QUEUE_SIZE, sizeof(WifiFrame));
  WiFi.persistent(false);
  WiFi.setAutoReconnect(false);
  WiFi.setMinSecurity(WIFI_AUTH_WPA_PSK);
  WiFi.onEvent([](WiFiEvent_t) { link_up = true; }, ARDUINO_EVENT_WIFI_STA_GOT_IP);
  WiFi.onEvent([](WiFiEvent_t) { link_up = false; }, ARDUINO_EVENT_WIFI_STA_DISCONNECTED);
  WiFi.onEvent([](WiFiEvent_t) { link_up = false; }, ARDUINO_EVENT_WIFI_STA_LOST_IP);
  WiFi.mode(WIFI_STA);
  WiFi.setSleep(true);
  start_ble();
  start_monitor();
  start_load_meter();
  xTaskCreatePinnedToCore(ping_task, "ping", 4096, nullptr, 2, nullptr, 0);
  Serial.println("\nBOOT");
}

void loop() {
  static uint32_t looped_at = millis();
  const uint32_t started = millis();
  slowest_loop_ms = std::max(slowest_loop_ms, started - looped_at);
  looped_at = started;
  read_commands();
  const uint32_t now = millis();
  update_connection(now);
  hop_channel(now);
  send_live(now);
  send_health(now);
  send_queued();
  watch_gatt(now);
  collect_scan();
  delay(2);
}
