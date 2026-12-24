#include <Arduino.h>
#include <WiFi.h>
#include <algorithm>

#include "esp_wifi.h"
#include "esp_wifi_types.h"
#include "ping/ping_sock.h"

#include "esp_bt.h"
#include "esp_bt_main.h"
#include "esp_gap_ble_api.h"

// Strong override so initArduino() keeps the BT controller memory reserved.
extern "C" bool btInUse() {
  return true;
}

struct LiveStats {
  uint32_t packets;
  uint32_t mgmt;
  uint32_t data;
  uint32_t ctrl;
  uint32_t rssiOffsetSum;
  int8_t maxRssi;
};

static LiveStats liveStats = {0, 0, 0, 0, 0, -127};
static portMUX_TYPE statsMux = portMUX_INITIALIZER_UNLOCKED;

static constexpr size_t MAX_CSI_BYTES = 384;
struct CsiFrame {
  uint32_t capturedAt;
  uint8_t channel;
  int8_t rssi;
  int8_t noiseFloor;
  bool firstWordInvalid;
  uint16_t len;
  uint8_t mac[6];
  int8_t data[MAX_CSI_BYTES];
  bool pending;
};

static CsiFrame csiFrame = {};
static portMUX_TYPE csiMux = portMUX_INITIALIZER_UNLOCKED;
static uint32_t lastCsiCaptureAt = 0;
static uint8_t apBssid[6] = {};
static esp_ping_handle_t gatewayPing = nullptr;

static String commandLine;
static String configuredSsid;
static String configuredPassword;
static bool connected = false;
static bool monitorEnabled = false;
static uint32_t connectStartedAt = 0;
static uint32_t lastReconnectAt = 0;
static uint32_t lastMetricAt = 0;
static uint8_t lockedChannel = 0;

struct BleAdvert {
  uint32_t capturedAt;
  uint8_t mac[6];
  int8_t rssi;
  int8_t txPower;
  uint8_t addrType;
  uint16_t mfgId;
  char name[33];
};

static constexpr size_t BLE_QUEUE_SIZE = 64;
static BleAdvert bleQueue[BLE_QUEUE_SIZE];
static size_t bleQueueHead = 0;
static size_t bleQueueCount = 0;
static portMUX_TYPE bleMux = portMUX_INITIALIZER_UNLOCKED;

static constexpr uint32_t BLE_SCAN_RESTART_MS = 500;
static bool bleWanted = true;
static bool bleEnabled = false;
static bool bleScanning = false;
static bool bleParamsSet = false;
static uint32_t lastBleScanStartAt = 0;

// Per-MAC emit throttle so DUPLICATE_DISABLE doesn't flood the UART.
struct SentEntry {
  bool used = false;
  uint8_t mac[6] = {};
  uint32_t lastSentAt = 0;
};
static constexpr size_t BLE_SENT_LOG_SIZE = 48;
static constexpr uint32_t BLE_PER_MAC_MIN_MS = 250;
static SentEntry bleSentLog[BLE_SENT_LOG_SIZE];

// Per-AP Wi-Fi frame emission (WDEV) throttle + queue.
static constexpr size_t WIFI_SENT_LOG_SIZE = 48;
static constexpr uint32_t WIFI_PER_BSSID_MIN_MS = 500;
static SentEntry wifiSentLog[WIFI_SENT_LOG_SIZE];
struct WifiDevSample {
  uint32_t capturedAt;
  uint8_t bssid[6];
  int8_t rssi;
  uint8_t channel;
  char kind;
};
static constexpr size_t WDEV_QUEUE_SIZE = 64;
static WifiDevSample wifiDevQueue[WDEV_QUEUE_SIZE];
static size_t wifiDevQueueHead = 0;
static size_t wifiDevQueueCount = 0;
static portMUX_TYPE wifiDevMux = portMUX_INITIALIZER_UNLOCKED;

static bool macRecentlySent(SentEntry* log, size_t logSize, const uint8_t* mac,
                            uint32_t now, uint32_t minMs);

static constexpr uint8_t HOP_CHANNELS[] = {1, 6, 11};
static constexpr uint32_t HOP_PERIOD_MS = 4000;
static size_t hopIndex = 0;
static uint32_t lastChannelHopAt = 0;

static void applyWifiPowerSave();

static int channelFrequencyMhz(uint8_t channel) {
  if (channel == 14) {
    return 2484;
  }
  if (channel >= 1 && channel <= 13) {
    return 2407 + (5 * channel);
  }
  return 0;
}

static const char* wifiAuthName(wifi_auth_mode_t auth) {
  switch (auth) {
    case WIFI_AUTH_OPEN:
      return "OPEN";
    case WIFI_AUTH_WEP:
      return "WEP";
    case WIFI_AUTH_WPA_PSK:
      return "WPA";
    case WIFI_AUTH_WPA2_PSK:
      return "WPA2";
    case WIFI_AUTH_WPA_WPA2_PSK:
      return "WPA/WPA2";
    case WIFI_AUTH_WPA2_ENTERPRISE:
      return "WPA2-ENT";
    case WIFI_AUTH_WPA3_PSK:
      return "WPA3";
    case WIFI_AUTH_WPA2_WPA3_PSK:
      return "WPA2/WPA3";
    case WIFI_AUTH_WAPI_PSK:
      return "WAPI";
    default:
      return "UNKNOWN";
  }
}

static const char* wifiStatusName(wl_status_t status) {
  switch (status) {
    case WL_IDLE_STATUS:
      return "idle";
    case WL_NO_SSID_AVAIL:
      return "ssid_not_found";
    case WL_SCAN_COMPLETED:
      return "scan_completed";
    case WL_CONNECTED:
      return "connected";
    case WL_CONNECT_FAILED:
      return "connect_failed";
    case WL_CONNECTION_LOST:
      return "connection_lost";
    case WL_DISCONNECTED:
      return "disconnected";
    default:
      return "unknown";
  }
}

static void promiscuousRxCallback(void* buffer, wifi_promiscuous_pkt_type_t type) {
  const wifi_promiscuous_pkt_t* packet = static_cast<wifi_promiscuous_pkt_t*>(buffer);
  if (!packet) {
    return;
  }

  const int8_t rssi = packet->rx_ctrl.rssi;
  portENTER_CRITICAL(&statsMux);
  liveStats.packets++;
  liveStats.rssiOffsetSum += static_cast<uint8_t>(rssi + 128);
  if (rssi > liveStats.maxRssi) {
    liveStats.maxRssi = rssi;
  }
  if (type == WIFI_PKT_MGMT) {
    liveStats.mgmt++;
  } else if (type == WIFI_PKT_DATA) {
    liveStats.data++;
  } else if (type == WIFI_PKT_CTRL) {
    liveStats.ctrl++;
  }
  portEXIT_CRITICAL(&statsMux);

  // Live per-AP RSSI from beacon / probe-response / FromDS data frames.
  if (packet->rx_ctrl.sig_len < 24) {
    return;
  }
  const uint8_t* payload = packet->payload;
  const uint8_t fc0 = payload[0];
  const uint8_t fc1 = payload[1];
  const uint8_t frameType = (fc0 >> 2) & 0x03;
  const uint8_t subType = (fc0 >> 4) & 0x0f;
  const uint8_t* bssid = nullptr;
  char kind = 0;
  if (frameType == 0 && subType == 8) {           // beacon
    bssid = payload + 16;
    kind = 'B';
  } else if (frameType == 0 && subType == 5) {    // probe response
    bssid = payload + 16;
    kind = 'P';
  } else if (frameType == 2 && (fc1 & 0x03) == 0x02) {  // FromDS data
    bssid = payload + 10;
    kind = 'D';
  }
  if (bssid == nullptr || (bssid[0] & 0x01) != 0) {
    return;
  }
  const uint32_t now = millis();
  portENTER_CRITICAL(&wifiDevMux);
  if (!macRecentlySent(wifiSentLog, WIFI_SENT_LOG_SIZE, bssid, now,
                       WIFI_PER_BSSID_MIN_MS)) {
    if (wifiDevQueueCount == WDEV_QUEUE_SIZE) {
      wifiDevQueueHead = (wifiDevQueueHead + 1) % WDEV_QUEUE_SIZE;
      wifiDevQueueCount = WDEV_QUEUE_SIZE - 1;
    }
    WifiDevSample& slot =
        wifiDevQueue[(wifiDevQueueHead + wifiDevQueueCount) % WDEV_QUEUE_SIZE];
    slot.capturedAt = now;
    memcpy(slot.bssid, bssid, 6);
    slot.rssi = rssi;
    slot.channel = packet->rx_ctrl.channel;
    slot.kind = kind;
    wifiDevQueueCount++;
  }
  portEXIT_CRITICAL(&wifiDevMux);
}

static void csiRxCallback(void*, wifi_csi_info_t* data) {
  if (!data || !data->buf || !data->len || memcmp(data->mac, apBssid, sizeof(apBssid)) != 0) {
    return;
  }

  const uint32_t now = millis();
  portENTER_CRITICAL(&csiMux);
  if (now - lastCsiCaptureAt >= 50) {
    lastCsiCaptureAt = now;
    csiFrame.capturedAt = now;
    csiFrame.channel = data->rx_ctrl.channel;
    csiFrame.rssi = data->rx_ctrl.rssi;
    csiFrame.noiseFloor = data->rx_ctrl.noise_floor;
    csiFrame.firstWordInvalid = data->first_word_invalid;
    csiFrame.len = std::min<size_t>(data->len, MAX_CSI_BYTES);
    memcpy(csiFrame.mac, data->mac, sizeof(csiFrame.mac));
    memcpy(csiFrame.data, data->buf, csiFrame.len);
    csiFrame.pending = true;
  }
  portEXIT_CRITICAL(&csiMux);
}

static void stopGatewayPing() {
  if (gatewayPing) {
    esp_ping_stop(gatewayPing);
    esp_ping_delete_session(gatewayPing);
    gatewayPing = nullptr;
  }
}

static void startGatewayPing() {
  stopGatewayPing();
  esp_ping_config_t config = ESP_PING_DEFAULT_CONFIG();
  ip_addr_t target = {};
  target.type = IPADDR_TYPE_V4;
  target.u_addr.ip4.addr = static_cast<uint32_t>(WiFi.gatewayIP());
  config.target_addr = target;
  config.count = ESP_PING_COUNT_INFINITE;
  config.interval_ms = 100;
  config.timeout_ms = 500;
  esp_ping_callbacks_t callbacks = {};
  esp_err_t result = esp_ping_new_session(&config, &callbacks, &gatewayPing);
  if (result == ESP_OK) {
    result = esp_ping_start(gatewayPing);
  }
  if (result != ESP_OK) {
    Serial.printf("ERROR,ping,start,%d\n", static_cast<int>(result));
  }
}

static void startCsi() {
  wifi_csi_config_t config = {
    .lltf_en = true,
    .htltf_en = true,
    .stbc_htltf2_en = true,
    .ltf_merge_en = false,
    .channel_filter_en = false,
    .manu_scale = false,
    .shift = 0,
  };

  esp_err_t result = esp_wifi_set_csi_config(&config);
  if (result != ESP_OK) {
    Serial.printf("ERROR,csi,set_config,%d\n", static_cast<int>(result));
    return;
  }
  result = esp_wifi_set_csi_rx_cb(csiRxCallback, nullptr);
  if (result != ESP_OK) {
    Serial.printf("ERROR,csi,set_callback,%d\n", static_cast<int>(result));
    return;
  }
  result = esp_wifi_set_csi(true);
  if (result != ESP_OK) {
    Serial.printf("ERROR,csi,enable,%d\n", static_cast<int>(result));
    return;
  }
  Serial.println("EVENT,CSI_ENABLED");
}

static void stopMonitor() {
  if (!monitorEnabled) {
    return;
  }
  esp_wifi_set_csi(false);
  esp_wifi_set_promiscuous(false);
  portENTER_CRITICAL(&csiMux);
  csiFrame.pending = false;
  portEXIT_CRITICAL(&csiMux);
  monitorEnabled = false;
}

static bool startMonitor(uint8_t channel) {
  if (channel == 0) {
    return false;
  }

  wifi_promiscuous_filter_t filter = {};
  filter.filter_mask = WIFI_PROMIS_FILTER_MASK_MGMT |
                       WIFI_PROMIS_FILTER_MASK_CTRL |
                       WIFI_PROMIS_FILTER_MASK_DATA;

  esp_err_t result = esp_wifi_set_promiscuous_filter(&filter);
  if (result != ESP_OK) {
    Serial.printf("ERROR,monitor,set_filter,%d\n", static_cast<int>(result));
    return false;
  }

  result = esp_wifi_set_promiscuous_rx_cb(promiscuousRxCallback);
  if (result != ESP_OK) {
    Serial.printf("ERROR,monitor,set_callback,%d\n", static_cast<int>(result));
    return false;
  }

  result = esp_wifi_set_promiscuous(true);
  if (result != ESP_OK) {
    Serial.printf("ERROR,monitor,enable,%d\n", static_cast<int>(result));
    return false;
  }

  const uint8_t currentChannel = static_cast<uint8_t>(WiFi.channel());
  if (!connected || currentChannel != channel) {
    result = esp_wifi_set_channel(channel, WIFI_SECOND_CHAN_NONE);
    if (result != ESP_OK) {
      esp_wifi_set_promiscuous(false);
      Serial.printf("ERROR,monitor,set_channel,%d\n", static_cast<int>(result));
      return false;
    }
  }

  lockedChannel = channel;
  monitorEnabled = true;
  if (connected) {
    startCsi();
  }
  Serial.printf(
    "EVENT,MONITORING,%u,%d\n",
    static_cast<unsigned int>(lockedChannel),
    channelFrequencyMhz(lockedChannel)
  );
  return true;
}

static void emitStatus() {
  Serial.printf(
    "STATUS,%s,%u,%d,%s,%s\n",
    wifiStatusName(WiFi.status()),
    static_cast<unsigned int>(WiFi.channel()),
    channelFrequencyMhz(static_cast<uint8_t>(WiFi.channel())),
    WiFi.localIP().toString().c_str(),
    monitorEnabled ? "monitoring" : "not_monitoring"
  );
}

static void connectToConfiguredWifi() {
  if (configuredSsid.length() == 0) {
    return;
  }

  stopGatewayPing();
  stopMonitor();
  WiFi.mode(WIFI_STA);
  applyWifiPowerSave();
  WiFi.disconnect(false);
  delay(100);
  WiFi.begin(configuredSsid.c_str(), configuredPassword.c_str());
  connectStartedAt = millis();
  lastReconnectAt = connectStartedAt;
  connected = false;
  Serial.println("EVENT,CONNECTING");
}

static void emitAccessPointScan() {
  stopMonitor();
  int count = WiFi.scanNetworks(false, true);
  Serial.printf("SCAN,%d\n", count);

  for (int i = 0; i < count; i++) {
    String ssid = WiFi.SSID(i);
    ssid.replace(",", " ");
    ssid.replace("\n", " ");
    ssid.replace("\r", " ");
    Serial.printf(
      "AP,%d,%s,%s,%d,%d,%d,%s\n",
      i,
      WiFi.BSSIDstr(i).c_str(),
      ssid.c_str(),
      WiFi.channel(i),
      channelFrequencyMhz(static_cast<uint8_t>(WiFi.channel(i))),
      WiFi.RSSI(i),
      wifiAuthName(WiFi.encryptionType(i))
    );
  }
  WiFi.scanDelete();

  if (connected && lockedChannel != 0) {
    startMonitor(lockedChannel);
  } else if (configuredSsid.length() == 0) {
    startMonitor(lockedChannel ? lockedChannel : 1);
  }
}

static void sanitizeBleName(const uint8_t* data, uint8_t length, char* out, size_t outSize) {
  size_t written = 0;
  for (uint8_t i = 0; i < length && written + 1 < outSize; ++i) {
    char value = static_cast<char>(data[i]);
    if (value == ',') {
      value = ' ';
    }
    if (value >= 0x20 && value <= 0x7e) {
      out[written++] = value;
    }
  }
  out[written] = '\0';
}

static bool macRecentlySent(SentEntry* log, size_t logSize, const uint8_t* mac,
                            uint32_t now, uint32_t minMs) {
  size_t home = 0;
  for (uint8_t i = 0; i < 6; ++i) {
    home = (home * 31 + mac[i]) % logSize;
  }
  size_t oldest = home;
  for (size_t probe = 0; probe < logSize; ++probe) {
    SentEntry& entry = log[(home + probe) % logSize];
    if (entry.used && memcmp(entry.mac, mac, 6) == 0) {
      if (now - entry.lastSentAt < minMs) {
        return true;
      }
      entry.lastSentAt = now;
      return false;
    }
    if (!entry.used) {
      entry.used = true;
      memcpy(entry.mac, mac, 6);
      entry.lastSentAt = now;
      return false;
    }
    if (entry.lastSentAt < log[oldest].lastSentAt) {
      oldest = (home + probe) % logSize;
    }
  }
  SentEntry& evicted = log[oldest];
  memcpy(evicted.mac, mac, 6);
  evicted.lastSentAt = now;
  return false;
}

static void enqueueBleAdvert(esp_ble_gap_cb_param_t* param) {
  auto& result = param->scan_rst;

  if (macRecentlySent(bleSentLog, BLE_SENT_LOG_SIZE, result.bda, millis(),
                      BLE_PER_MAC_MIN_MS)) {
    return;
  }

  BleAdvert advert = {};
  advert.capturedAt = millis();
  memcpy(advert.mac, result.bda, sizeof(advert.mac));
  advert.rssi = static_cast<int8_t>(result.rssi);
  advert.addrType = static_cast<uint8_t>(result.ble_addr_type);
  advert.txPower = 127;
  advert.mfgId = 0xFFFF;
  advert.name[0] = '\0';

  uint8_t length = 0;
  uint8_t* nameData = esp_ble_resolve_adv_data(result.ble_adv, ESP_BLE_AD_TYPE_NAME_CMPL, &length);
  if (nameData == nullptr || length == 0) {
    nameData = esp_ble_resolve_adv_data(result.ble_adv, ESP_BLE_AD_TYPE_NAME_SHORT, &length);
  }
  if (nameData != nullptr && length > 0) {
    sanitizeBleName(nameData, length, advert.name, sizeof(advert.name));
  }

  uint8_t* txData = esp_ble_resolve_adv_data(result.ble_adv, ESP_BLE_AD_TYPE_TX_PWR, &length);
  if (txData != nullptr && length >= 1) {
    advert.txPower = static_cast<int8_t>(txData[0]);
  }

  uint8_t* mfgData = esp_ble_resolve_adv_data(
    result.ble_adv, ESP_BLE_AD_MANUFACTURER_SPECIFIC_TYPE, &length);
  if (mfgData != nullptr && length >= 2) {
    advert.mfgId = static_cast<uint16_t>(mfgData[0]) |
                   (static_cast<uint16_t>(mfgData[1]) << 8);
  }

  portENTER_CRITICAL(&bleMux);
  if (bleQueueCount == BLE_QUEUE_SIZE) {
    bleQueueHead = (bleQueueHead + 1) % BLE_QUEUE_SIZE;
    bleQueueCount = BLE_QUEUE_SIZE - 1;
  }
  bleQueue[(bleQueueHead + bleQueueCount) % BLE_QUEUE_SIZE] = advert;
  bleQueueCount++;
  portEXIT_CRITICAL(&bleMux);
}

static void bleGapCallback(esp_gap_ble_cb_event_t event, esp_ble_gap_cb_param_t* param) {
  switch (event) {
    case ESP_GAP_BLE_SCAN_PARAM_SET_COMPLETE_EVT:
      bleParamsSet = param->scan_param_cmpl.status == ESP_BT_STATUS_SUCCESS;
      break;
    case ESP_GAP_BLE_SCAN_START_COMPLETE_EVT:
      bleScanning = param->scan_start_cmpl.status == ESP_BT_STATUS_SUCCESS;
      break;
    case ESP_GAP_BLE_SCAN_STOP_COMPLETE_EVT:
      bleScanning = false;
      break;
    case ESP_GAP_BLE_SCAN_RESULT_EVT:
      if (param->scan_rst.search_evt == ESP_GAP_SEARCH_INQ_RES_EVT) {
        enqueueBleAdvert(param);
      } else if (param->scan_rst.search_evt == ESP_GAP_SEARCH_INQ_CMPL_EVT) {
        bleScanning = false;
      }
      break;
    default:
      break;
  }
}

static bool initBle() {
  esp_err_t result = esp_bt_controller_mem_release(ESP_BT_MODE_CLASSIC_BT);
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,mem_release,%d\n", static_cast<int>(result));
    return false;
  }

  esp_bt_controller_config_t btConfig = BT_CONTROLLER_INIT_CONFIG_DEFAULT();
  result = esp_bt_controller_init(&btConfig);
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,controller_init,%d\n", static_cast<int>(result));
    return false;
  }

  result = esp_bt_controller_enable(ESP_BT_MODE_BTDM);
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,controller_enable,%d\n", static_cast<int>(result));
    return false;
  }

  result = esp_bluedroid_init();
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,bluedroid_init,%d\n", static_cast<int>(result));
    return false;
  }

  result = esp_bluedroid_enable();
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,bluedroid_enable,%d\n", static_cast<int>(result));
    return false;
  }

  result = esp_ble_gap_register_callback(bleGapCallback);
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,register_callback,%d\n", static_cast<int>(result));
    return false;
  }

  esp_ble_scan_params_t scanParams = {};
  scanParams.scan_type = BLE_SCAN_TYPE_PASSIVE;
  scanParams.own_addr_type = BLE_ADDR_TYPE_PUBLIC;
  scanParams.scan_filter_policy = BLE_SCAN_FILTER_ALLOW_ALL;
  scanParams.scan_interval = 0x60;
  scanParams.scan_window = 0x18;
  scanParams.scan_duplicate = BLE_SCAN_DUPLICATE_DISABLE;
  result = esp_ble_gap_set_scan_params(&scanParams);
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,set_scan_params,%d\n", static_cast<int>(result));
    return false;
  }

  bleEnabled = true;
  Serial.println("EVENT,BLE_ENABLED");
  return true;
}

// ESP32 SW coexistence aborts if Wi-Fi modem sleep is disabled while the
// BT controller is enabled, so PS_NONE is only allowed before BLE init.
static void applyWifiPowerSave() {
  WiFi.setSleep(bleWanted || bleEnabled);
}

static void setBleWanted(bool enabled) {
  bleWanted = enabled;
  applyWifiPowerSave();
  if (!enabled && bleScanning) {
    esp_ble_gap_stop_scanning();
  }
  Serial.println(enabled ? "EVENT,BLE_ON" : "EVENT,BLE_OFF");
}

static uint32_t lastBleInitAttemptAt = 0;

static void updateBleScan(uint32_t now) {
  if (!bleWanted) {
    return;
  }
  if (!bleEnabled) {
    if (now - lastBleInitAttemptAt >= 5000) {
      lastBleInitAttemptAt = now;
      bleEnabled = initBle();
    }
    return;
  }
  if (!bleParamsSet || bleScanning) {
    return;
  }
  if (now - lastBleScanStartAt < BLE_SCAN_RESTART_MS) {
    return;
  }
  lastBleScanStartAt = now;
  const esp_err_t result = esp_ble_gap_start_scanning(0);
  if (result != ESP_OK) {
    Serial.printf("ERROR,ble,start_scan,%d\n", static_cast<int>(result));
  }
}

static void updateChannelHop(uint32_t now) {
  if (connected || !monitorEnabled || configuredSsid.length() != 0) {
    return;
  }
  if (now - lastChannelHopAt < HOP_PERIOD_MS) {
    return;
  }
  lastChannelHopAt = now;
  hopIndex = (hopIndex + 1) % (sizeof(HOP_CHANNELS) / sizeof(HOP_CHANNELS[0]));
  const uint8_t nextChannel = HOP_CHANNELS[hopIndex];
  if (esp_wifi_set_channel(nextChannel, WIFI_SECOND_CHAN_NONE) == ESP_OK) {
    lockedChannel = nextChannel;
  }
}

static void emitWifiDevices() {
  static constexpr char hex[] = "0123456789abcdef";
  for (;;) {
    WifiDevSample sample;
    portENTER_CRITICAL(&wifiDevMux);
    if (wifiDevQueueCount == 0) {
      portEXIT_CRITICAL(&wifiDevMux);
      return;
    }
    sample = wifiDevQueue[wifiDevQueueHead];
    wifiDevQueueHead = (wifiDevQueueHead + 1) % WDEV_QUEUE_SIZE;
    wifiDevQueueCount--;
    portEXIT_CRITICAL(&wifiDevMux);

    char bssid[13];
    for (size_t i = 0; i < sizeof(sample.bssid); ++i) {
      bssid[2 * i] = hex[sample.bssid[i] >> 4];
      bssid[2 * i + 1] = hex[sample.bssid[i] & 0x0f];
    }
    bssid[12] = '\0';
    Serial.printf(
      "WDEV,%lu,%s,%d,%u,%c\n",
      static_cast<unsigned long>(sample.capturedAt),
      bssid,
      sample.rssi,
      static_cast<unsigned int>(sample.channel),
      sample.kind
    );
  }
}

static void emitBleDevices() {
  static constexpr char hex[] = "0123456789abcdef";
  for (;;) {
    BleAdvert advert;
    portENTER_CRITICAL(&bleMux);
    if (bleQueueCount == 0) {
      portEXIT_CRITICAL(&bleMux);
      return;
    }
    advert = bleQueue[bleQueueHead];
    bleQueueHead = (bleQueueHead + 1) % BLE_QUEUE_SIZE;
    bleQueueCount--;
    portEXIT_CRITICAL(&bleMux);

    char mac[13];
    for (size_t i = 0; i < sizeof(advert.mac); ++i) {
      mac[2 * i] = hex[advert.mac[i] >> 4];
      mac[2 * i + 1] = hex[advert.mac[i] & 0x0f];
    }
    mac[12] = '\0';

    if (advert.mfgId != 0xFFFF) {
      Serial.printf(
        "BLE,%lu,%s,%d,%d,%u,%04x,%s\n",
        static_cast<unsigned long>(advert.capturedAt),
        mac,
        advert.rssi,
        advert.txPower,
        static_cast<unsigned int>(advert.addrType),
        static_cast<unsigned int>(advert.mfgId),
        advert.name
      );
    } else {
      Serial.printf(
        "BLE,%lu,%s,%d,%d,%u,,%s\n",
        static_cast<unsigned long>(advert.capturedAt),
        mac,
        advert.rssi,
        advert.txPower,
        static_cast<unsigned int>(advert.addrType),
        advert.name
      );
    }
  }
}

static void handleCommand(const String& line) {
  if (line.startsWith("WIFI\t")) {
    const int separator = line.indexOf('\t', 5);
    if (separator < 0) {
      Serial.println("ERROR,bad_wifi_command");
      return;
    }
    configuredSsid = line.substring(5, separator);
    configuredPassword = line.substring(separator + 1);
    connectToConfiguredWifi();
  } else if (line == "STATUS") {
    emitStatus();
  } else if (line == "SCAN") {
    emitAccessPointScan();
  } else if (line == "MONITOR") {
    if (connected) {
      startMonitor(static_cast<uint8_t>(WiFi.channel()));
    }
  } else if (line == "DISCONNECT") {
    configuredSsid = "";
    configuredPassword = "";
    stopGatewayPing();
    stopMonitor();
    WiFi.disconnect(true);
    connected = false;
    Serial.println("EVENT,DISCONNECTED");
  } else if (line == "BLE ON") {
    setBleWanted(true);
  } else if (line == "BLE OFF") {
    setBleWanted(false);
  } else if (line.length() > 0) {
    Serial.println("ERROR,unknown_command");
  }
}

static void readSerialCommands() {
  while (Serial.available() > 0) {
    const char value = static_cast<char>(Serial.read());
    if (value == '\r') {
      continue;
    }
    if (value == '\n') {
      handleCommand(commandLine);
      commandLine = "";
    } else if (commandLine.length() < 512) {
      commandLine += value;
    }
  }
}

static void updateConnectionState() {
  const wl_status_t status = WiFi.status();
  const bool nowConnected = status == WL_CONNECTED;

  if (nowConnected && !connected) {
    connected = true;
    lockedChannel = static_cast<uint8_t>(WiFi.channel());
    memcpy(apBssid, WiFi.BSSID(), sizeof(apBssid));
    startMonitor(lockedChannel);
    startGatewayPing();
    Serial.printf(
      "EVENT,CONNECTED,%s,%u,%d,%s\n",
      WiFi.localIP().toString().c_str(),
      static_cast<unsigned int>(lockedChannel),
      channelFrequencyMhz(lockedChannel),
      WiFi.SSID().c_str()
    );
  } else if (!nowConnected && connected) {
    connected = false;
    stopGatewayPing();
    stopMonitor();
    Serial.printf("EVENT,DISCONNECTED,%s\n", wifiStatusName(status));
  }

  if (!connected && configuredSsid.length() > 0 && millis() - lastReconnectAt > 10000) {
    connectToConfiguredWifi();
  }
}

static void emitLiveMetrics(uint32_t now) {
  if (now - lastMetricAt < 100) {
    return;
  }
  lastMetricAt = now;

  LiveStats snapshot;
  portENTER_CRITICAL(&statsMux);
  snapshot = liveStats;
  liveStats.packets = 0;
  liveStats.mgmt = 0;
  liveStats.data = 0;
  liveStats.ctrl = 0;
  liveStats.rssiOffsetSum = 0;
  liveStats.maxRssi = -127;
  portEXIT_CRITICAL(&statsMux);

  const uint8_t channel = connected ? static_cast<uint8_t>(WiFi.channel()) : lockedChannel;
  const int averageRssi = snapshot.packets > 0
      ? static_cast<int>(snapshot.rssiOffsetSum / snapshot.packets) - 128
      : -127;
  const int apRssi = connected ? WiFi.RSSI() : -127;

  Serial.printf(
    "LIVE,%lu,%u,%d,%lu,%d,%d,%d,%lu,%lu,%lu\n",
    static_cast<unsigned long>(now),
    static_cast<unsigned int>(channel),
    channelFrequencyMhz(channel),
    static_cast<unsigned long>(snapshot.packets),
    averageRssi,
    snapshot.maxRssi,
    apRssi,
    static_cast<unsigned long>(snapshot.mgmt),
    static_cast<unsigned long>(snapshot.data),
    static_cast<unsigned long>(snapshot.ctrl)
  );
}

static void emitCsiFrame() {
  CsiFrame snapshot;
  portENTER_CRITICAL(&csiMux);
  if (!csiFrame.pending) {
    portEXIT_CRITICAL(&csiMux);
    return;
  }
  snapshot = csiFrame;
  csiFrame.pending = false;
  portEXIT_CRITICAL(&csiMux);

  static constexpr char hex[] = "0123456789abcdef";
  char payload[2 * MAX_CSI_BYTES + 1];
  for (size_t i = 0; i < snapshot.len; ++i) {
    const uint8_t value = static_cast<uint8_t>(snapshot.data[i]);
    payload[2 * i] = hex[value >> 4];
    payload[2 * i + 1] = hex[value & 0x0f];
  }
  payload[2 * snapshot.len] = '\n';
  Serial.printf(
    "CSI,%lu,%u,%d,%d,%d,%u,%02x%02x%02x%02x%02x%02x,",
    static_cast<unsigned long>(snapshot.capturedAt),
    static_cast<unsigned int>(snapshot.channel),
    snapshot.rssi,
    snapshot.noiseFloor,
    snapshot.firstWordInvalid ? 1 : 0,
    static_cast<unsigned int>(snapshot.len),
    snapshot.mac[0], snapshot.mac[1], snapshot.mac[2],
    snapshot.mac[3], snapshot.mac[4], snapshot.mac[5]
  );
  Serial.write(payload, 2 * snapshot.len + 1);
}

void setup() {
  Serial.begin(115200);
  Serial.setTimeout(20);
  delay(100);
  WiFi.mode(WIFI_STA);
  applyWifiPowerSave();
  Serial.println("BOOT,wifi-live-monitor,2");
  initBle();
  startMonitor(1);
  emitStatus();
}

void loop() {
  const uint32_t now = millis();
  readSerialCommands();
  updateConnectionState();
  updateBleScan(now);
  updateChannelHop(now);
  emitLiveMetrics(now);
  emitCsiFrame();
  emitBleDevices();
  emitWifiDevices();
  delay(5);
}
