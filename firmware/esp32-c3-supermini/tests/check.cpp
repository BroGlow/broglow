// Host-only contract tests; mocks below compile the real firmware, without
// hardware.

#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <cstdarg>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <string>
#include <vector>

uint32_t now = 0;
uint32_t millis() { return now; }
void delay(uint32_t duration) { now += duration; }
void (*serialAvailableHook)() = nullptr;
struct MockSerial {
  std::deque<char> input;
  std::string output;
  unsigned baud = 0;
  bool flood = false;
  void begin(unsigned value) { baud = value; }
  size_t available() {
    if (serialAvailableHook) serialAvailableHook();
    return input.size();
  }
  int read() {
    char value = input.front();
    input.pop_front();
    if (flood) input.push_back('x');
    return value;
  }
  void print(const char* value) { output += value; }
  void printf(const char* format, ...) {
    char buffer[512];
    va_list args;
    va_start(args, format);
    vsnprintf(buffer, sizeof(buffer), format, args);
    va_end(args);
    output += buffer;
  }
} Serial;

constexpr int LOW = 0, HIGH = 1, OUTPUT = 1, INPUT_PULLUP = 2;
int buttonLevel = HIGH;
std::array<int, 22> levels{};
void pinMode(size_t, int) {}
void digitalWrite(size_t pin, int value) { levels.at(pin) = value; }
int digitalRead(size_t pin) { return pin == 9 ? buttonLevel : levels.at(pin); }
// Observe physical pins; channel assignments, PWM frequency and resolution may
// vary.
std::array<int, 6> pwmPins{{-1, -1, -1, -1, -1, -1}};
std::array<unsigned, 6> pwmDuty{}, pwmResolution{};
double ledcSetup(size_t channel, double frequency, unsigned resolution) {
  pwmResolution.at(channel) = resolution;
  return frequency;
}
void ledcWrite(size_t channel, unsigned duty) { pwmDuty.at(channel) = duty; }
void ledcAttachPin(int pin, size_t channel) { pwmPins.at(channel) = pin; }
struct MockEsp {
  uint64_t getEfuseMac() { return 0x244592936314ULL; }
} ESP;

constexpr int ESP_OK = 0, ESP_GATT_OK = 0, ESP_GATT_PERM_WRITE_ENCRYPTED = 0x20,
              ESP_GATT_PERM_READ_ENCRYPTED = 2;
constexpr int CONFIG_BT_SMP_MAX_BONDS = 15;
constexpr int BLE_ADDR_TYPE_PUBLIC = 0, BLE_ADDR_TYPE_RANDOM = 1;
void esp_fill_random(void* out, size_t size) {
  static uint8_t sample = 0;
  std::memset(out, ++sample, size);
}
using nvs_handle_t = unsigned;
constexpr int NVS_READWRITE = 1;
std::string storedLampName;
int nameCommits = 0;
bool nameStorageFails = false;
int nvs_open(const char* space, int mode, nvs_handle_t* handle) {
  assert(std::string(space) == "broglow" && mode == NVS_READWRITE);
  *handle = 1;
  return ESP_OK;
}
int nvs_get_str(nvs_handle_t handle, const char* key, char* value,
                size_t* size) {
  assert(handle == 1 && std::string(key) == "name");
  if (storedLampName.size() + 1 > *size) return -1;
  *size = storedLampName.size() + 1;
  std::memcpy(value, storedLampName.c_str(), *size);
  return ESP_OK;
}
int nvs_set_str(nvs_handle_t handle, const char* key, const char* value) {
  assert(handle == 1 && std::string(key) == "name");
  if (nameStorageFails) return -1;
  storedLampName = value;
  return ESP_OK;
}
int nvs_commit(nvs_handle_t handle) {
  assert(handle == 1);
  ++nameCommits;
  return ESP_OK;
}
constexpr int ESP_LE_AUTH_REQ_SC_BOND = 9, ESP_IO_CAP_NONE = 3;
constexpr int ESP_BLE_ENC_KEY_MASK = 1, ESP_BLE_ID_KEY_MASK = 2;
constexpr int ESP_BLE_ONLY_ACCEPT_SPECIFIED_AUTH_ENABLE = 1;
constexpr int ESP_BLE_SM_ONLY_ACCEPT_SPECIFIED_SEC_AUTH = 6;
struct esp_ble_auth_cmpl_t {
  bool success;
  uint8_t fail_reason;
  uint8_t bd_addr[6]{};
};
struct esp_ble_bond_dev_t {
  uint8_t bd_addr[6];
  struct {
    uint8_t key_mask;
    struct {
      uint8_t static_addr[6];
      uint8_t addr_type;
    } pid_key;
  } bond_key{};
};
bool bondListFails = false;
std::vector<esp_ble_bond_dev_t> mockBonds;
unsigned bondCountReads = 0;
int esp_ble_get_bond_device_num() {
  ++bondCountReads;
  return static_cast<int>(mockBonds.size());
}
int esp_ble_get_bond_device_list(int* count, esp_ble_bond_dev_t* output) {
  if (bondListFails) return -1;
  *count = std::min(*count, static_cast<int>(mockBonds.size()));
  std::memcpy(output, mockBonds.data(), *count * sizeof(*output));
  return ESP_OK;
}
int esp_ble_remove_bond_device(uint8_t* address) {
  for (auto it = mockBonds.begin(); it != mockBonds.end(); ++it) {
    if (std::memcmp(it->bd_addr, address, 6) == 0) {
      mockBonds.erase(it);
      return ESP_OK;
    }
  }
  return -1;
}
bool strictSecurity = false;
int esp_ble_gap_set_security_param(int type, uint8_t* value, size_t length) {
  assert(type == ESP_BLE_SM_ONLY_ACCEPT_SPECIFIED_SEC_AUTH && length == 1);
  strictSecurity = *value == ESP_BLE_ONLY_ACCEPT_SPECIFIED_AUTH_ENABLE;
  return ESP_OK;
}
struct BLESecurityCallbacks {
  virtual uint32_t onPassKeyRequest() = 0;
  virtual void onPassKeyNotify(uint32_t) = 0;
  virtual bool onSecurityRequest() = 0;
  virtual void onAuthenticationComplete(esp_ble_auth_cmpl_t) = 0;
  virtual bool onConfirmPIN(uint32_t) = 0;
  virtual ~BLESecurityCallbacks() = default;
};
struct BLESecurity {
  static inline int auth = 0, capability = -1, keySize = 0, initKey = 0,
                    respKey = 0;
  void setAuthenticationMode(int value) { auth = value; }
  void setCapability(int value) { capability = value; }
  void setKeySize(int value) { keySize = value; }
  void setInitEncryptionKey(int value) { initKey = value; }
  void setRespEncryptionKey(int value) { respKey = value; }
};

using esp_gatt_if_t = uint8_t;
enum esp_gap_ble_cb_event_t {
  ESP_GAP_BLE_KEY_EVT,
  ESP_GAP_BLE_REMOVE_BOND_DEV_COMPLETE_EVT
};
struct esp_ble_gap_cb_param_t {};
enum esp_gatts_cb_event_t {
  ESP_GATTS_CONNECT_EVT,
  ESP_GATTS_DISCONNECT_EVT,
  ESP_GATTS_WRITE_EVT,
  ESP_GATTS_SEND_SERVICE_CHANGE_EVT
};
struct esp_ble_gatts_cb_param_t {
  struct {
    uint8_t remote_bda[6];
    uint16_t conn_id;
  } connect;
  struct {
    uint16_t conn_id;
    uint8_t bda[6];
  } read;
  struct {
    uint16_t conn_id, handle, offset, len;
    uint8_t bda[6];
    bool need_rsp, is_prep;
    uint8_t* value;
  } write;
  struct {
    int status;
  } service_change;
};
using gatts_event_handler = void (*)(esp_gatts_cb_event_t, esp_gatt_if_t,
                                     esp_ble_gatts_cb_param_t*);
uint8_t mockChangeMode = 0, mockChangeModeResult = 0;
extern "C" uint8_t BTA_GATTS_SetServiceChangeMode(uint8_t mode) {
  assert(mode == 1);
  mockChangeMode = mode;
  return mockChangeModeResult;
}
unsigned mockChangeRequests = 0;
esp_gatt_if_t mockChangeInterface = 0;
uint8_t mockChangeAddress[6]{};
int mockChangeRequestResult = 0;
int esp_ble_gatts_send_service_change_indication(esp_gatt_if_t interface,
                                                 uint8_t* address) {
  assert(mockChangeMode == 1 && mockChangeModeResult == 0);
  ++mockChangeRequests;
  mockChangeInterface = interface;
  std::memcpy(mockChangeAddress, address, sizeof(mockChangeAddress));
  return mockChangeRequestResult;
}

struct BLECharacteristic;
struct BLEServer;
struct BLECharacteristicCallbacks {
  virtual void onRead(BLECharacteristic*, esp_ble_gatts_cb_param_t*) {}
  virtual void onWrite(BLECharacteristic*) {}
  virtual ~BLECharacteristicCallbacks() = default;
};
struct BLEServerCallbacks {
  virtual void onConnect(BLEServer*) {}
  virtual void onDisconnect(BLEServer*) {}
  virtual ~BLEServerCallbacks() = default;
};
struct BLECharacteristic {
  static constexpr int PROPERTY_WRITE = 1;
  static constexpr int PROPERTY_READ = 2;
  BLECharacteristicCallbacks* callbacks = nullptr;
  std::string value, uuid;
  int properties = 0;
  int permissions = 0;
  uint16_t getHandle() const { return 11; }
  void setCallbacks(BLECharacteristicCallbacks* value) { callbacks = value; }
  std::string getValue() { return value; }
  void setValue(const std::string& bytes) { value = bytes; }
  void setAccessPermissions(int value) { permissions = value; }
  bool write(const std::string& bytes, bool encrypted = true) {
    if ((permissions & ESP_GATT_PERM_WRITE_ENCRYPTED) && !encrypted)
      return false;
    value = bytes;
    callbacks->onWrite(this);
    return true;
  }
} characteristic, brightnessCharacteristic, nameCharacteristic,
    versionCharacteristic, schemaCharacteristic;
struct BLEService {
  std::string uuid;
  bool started = false;
  BLECharacteristic* createCharacteristic(const char* value, int properties) {
    auto* target =
        std::string(value) == "7d2ea28f-f7bd-485a-bd9d-92ad6ecfe93e"
            ? &schemaCharacteristic
        : std::string(value) == "7d2ea28e-f7bd-485a-bd9d-92ad6ecfe93e"
            ? &versionCharacteristic
        : std::string(value) == "7d2ea28d-f7bd-485a-bd9d-92ad6ecfe93e"
            ? &nameCharacteristic
        : std::string(value) == "7d2ea28c-f7bd-485a-bd9d-92ad6ecfe93e"
            ? &brightnessCharacteristic
            : &characteristic;
    target->uuid = value;
    target->properties = properties;
    return target;
  }
  void start() { started = true; }
} service;
struct BLEServer {
  BLEServerCallbacks* callbacks = nullptr;
  void setCallbacks(BLEServerCallbacks* value) { callbacks = value; }
  BLEService* createService(const char* value) {
    service.uuid = value;
    return &service;
  }
  uint16_t getConnId() { return 42; }
  void disconnect(uint16_t id) {
    assert(id == 42);
    callbacks->onDisconnect(this);
  }
} server;
constexpr uint8_t ESP_BLE_ADV_FLAG_GEN_DISC = 2,
                  ESP_BLE_ADV_FLAG_BREDR_NOT_SPT = 4;
struct BLEUUID {
  std::string value;
  explicit BLEUUID(const char* value) : value(value) {}
};
struct BLEAdvertisementData {
  std::string uuid, name, manufacturer, payload;
  uint8_t flags = 0;
  void add(size_t size) {
    if (payload.size() + size <= 31) payload.append(size, '\0');
  }
  void setFlags(uint8_t value) {
    flags = value;
    add(3);
  }
  void setCompleteServices(BLEUUID value) {
    uuid = value.value;
    add(18);
  }
  void setManufacturerData(std::string value) {
    manufacturer = value;
    add(value.size() + 2);
  }
  void setName(std::string value) {
    name = value;
    add(value.size() + 2);
  }
  std::string getPayload() { return payload; }
};
struct BLEAdvertising {
  BLEAdvertisementData advertisement, scanResponse;
  bool active = false;
  void setAdvertisementData(BLEAdvertisementData& value) {
    advertisement = value;
  }
  void setScanResponseData(BLEAdvertisementData& value) {
    scanResponse = value;
  }
  void start() { active = true; }
  void stop() { active = false; }
} advertising;
struct BLEDevice {
  static inline std::string name;
  static inline BLESecurityCallbacks* security = nullptr;
  static inline gatts_event_handler gattsHandler = nullptr;
  using GapHandler = void (*)(esp_gap_ble_cb_event_t, esp_ble_gap_cb_param_t*);
  static inline GapHandler gapHandler = nullptr;
  static void setCustomGapHandler(GapHandler value) { gapHandler = value; }
  static void init(const std::string& value) { name = value; }
  static void setCustomGattsHandler(gatts_event_handler value) {
    gattsHandler = value;
  }
  static void setSecurityCallbacks(BLESecurityCallbacks* value) {
    security = value;
  }
  static BLEServer* createServer() { return &server; }
  static BLEAdvertising* getAdvertising() { return &advertising; }
  static void startAdvertising() { advertising.start(); }
};
bool nameApplyFails = false;
int esp_ble_gap_set_device_name(const char* value) {
  if (nameApplyFails) return -1;
  BLEDevice::name = value;
  return ESP_OK;
}

#define configASSERT(value) assert(value)
constexpr int pdTRUE = 1;
struct MockQueue {
  std::vector<char> data;
  bool pending = false;
};
std::deque<MockQueue> queues;
using QueueHandle_t = MockQueue*;
void (*queueReceiveHook)(QueueHandle_t) = nullptr;
QueueHandle_t xQueueCreate(size_t, size_t size) {
  queues.emplace_back();
  auto& queue = queues.back();
  queue.data.resize(size);
  return &queue;
}
int xQueueOverwrite(QueueHandle_t handle, const void* event) {
  std::memcpy(handle->data.data(), event, handle->data.size());
  handle->pending = true;
  return pdTRUE;
}
int xQueueReceive(QueueHandle_t handle, void* event, unsigned) {
  if (queueReceiveHook) queueReceiveHook(handle);
  if (!handle->pending) return 0;
  std::memcpy(event, handle->data.data(), handle->data.size());
  handle->pending = false;
  return pdTRUE;
}

#include "../src/main.cpp"

void feed(const std::string& bytes) {
  Serial.input.insert(Serial.input.end(), bytes.begin(), bytes.end());
  do {
    loop();
  } while (!Serial.input.empty());
}
void at(uint32_t time) {
  now = time;
  loop();
}
void statusAt(uint32_t time, const std::string& bytes) {
  now = time;
  characteristic.write(bytes);
  loop();
}
void brightnessAt(uint32_t time, uint8_t percent) {
  now = time;
  brightnessCharacteristic.write(std::string(1, static_cast<char>(percent)));
  loop();
}
void previewAt(uint32_t time, uint8_t percent, uint8_t mode = 1) {
  now = time;
  brightnessCharacteristic.write(
      std::string{static_cast<char>(percent), static_cast<char>(mode)});
  loop();
}
void connectPeer() {
  advertising.active = false;
  server.callbacks->onConnect(&server);
}
void disconnectPeer() { server.callbacks->onDisconnect(&server); }
double pinDuty(int pin) {
  for (size_t channel = 0; channel < pwmPins.size(); ++channel) {
    if (pwmPins[channel] == pin)
      return 255.0 * pwmDuty[channel] / ((1u << pwmResolution[channel]) - 1);
  }
  return levels.at(pin) == HIGH ? 255 : 0;
}
void expectLamp(int red, int yellow, int green, int builtin = -1) {
  const auto matches = [](double actual, int expected) {
    return std::abs(actual - expected) <=
           (expected == 0 || expected == 255 ? 0 : 1);
  };
  for (const auto& expected :
       {std::pair<int, int>{0, red}, {1, yellow}, {3, green}})
    assert(matches(pinDuty(expected.first), expected.second));
  if (BUILTIN_LED_PIN < 0) {
    assert(std::find(pwmPins.begin(), pwmPins.end(), 8) == pwmPins.end());
  } else if (builtin >= 0) {
    const auto actual = BUILTIN_LED_ACTIVE_LOW ? 255 - pinDuty(BUILTIN_LED_PIN)
                                               : pinDuty(BUILTIN_LED_PIN);
    assert(matches(actual, builtin));
  }
}
void checkAt(uint32_t time, int red, int yellow, int green, int builtin) {
  at(time);
  expectLamp(red, yellow, green, builtin);
}
void bondedBoot() {
  mockBonds = {{{1, 2, 3, 4, 5, 6}}};
  // Existing scenarios use time zero after startup; exercise clock wrap too.
  now = UINT32_MAX - 2999;
  setup();
  at(0);
}

void protocolChecks() {
  bondedBoot();
  assert(Serial.baud == 115200 && advertising.active);
  assert(service.started &&
         service.uuid == "7d2ea28a-f7bd-485a-bd9d-92ad6ecfe93e");
  assert(characteristic.uuid == "7d2ea28b-f7bd-485a-bd9d-92ad6ecfe93e");
  assert(brightnessCharacteristic.uuid ==
         "7d2ea28c-f7bd-485a-bd9d-92ad6ecfe93e");
  assert(nameCharacteristic.uuid == "7d2ea28d-f7bd-485a-bd9d-92ad6ecfe93e");
  for (auto* target :
       {&characteristic, &brightnessCharacteristic, &nameCharacteristic}) {
    assert(target->properties & BLECharacteristic::PROPERTY_WRITE);
    assert(target->permissions & ESP_GATT_PERM_WRITE_ENCRYPTED);
    assert(!target->write("R", false));
  }
  // The version is readable without encryption and reported on its own serial
  // line at boot and after INFO, so pair-line parsers stay unchanged.
  const std::string version = BROGLOW_FIRMWARE_VERSION;
  assert(versionCharacteristic.uuid == "7d2ea28e-f7bd-485a-bd9d-92ad6ecfe93e");
  assert(versionCharacteristic.properties == BLECharacteristic::PROPERTY_READ);
  assert(!(versionCharacteristic.permissions & ESP_GATT_PERM_WRITE_ENCRYPTED));
  assert(versionCharacteristic.value == version);
  assert(schemaCharacteristic.uuid == "7d2ea28f-f7bd-485a-bd9d-92ad6ecfe93e");
  assert(
      schemaCharacteristic.properties ==
      (BLECharacteristic::PROPERTY_READ | BLECharacteristic::PROPERTY_WRITE));
  assert(schemaCharacteristic.permissions ==
         (ESP_GATT_PERM_READ_ENCRYPTED | ESP_GATT_PERM_WRITE_ENCRYPTED));
  const std::string versionLine = "version=" + version + "\n";
  assert(Serial.output.find(versionLine) != std::string::npos);
  Serial.output.clear();
  feed("INFO\n");
  const auto pairLine = Serial.output.find("broglow_pair identity=");
  assert(pairLine != std::string::npos);
  assert(Serial.output.find(versionLine, pairLine) != std::string::npos);
  assert(strictSecurity && BLESecurity::auth == ESP_LE_AUTH_REQ_SC_BOND);
  assert(BLESecurity::capability == ESP_IO_CAP_NONE &&
         BLESecurity::keySize == 16);
  assert((BLESecurity::initKey & 3) == 3 && (BLESecurity::respKey & 3) == 3);
  assert(advertising.advertisement.uuid ==
         "7d2ea28a-f7bd-485a-bd9d-92ad6ecfe93e");
  assert(advertising.advertisement.manufacturer ==
         std::string("\xff\xff\x14\x63\x93\x92\x45\x24", 8));
  expectLamp(0, 0, 0, 0);
  feed("G");
  expectLamp(0, 0, 0, 0);
  feed("\r\n");
  expectLamp(0, 0, 255);
  now = 2000;
  feed("Y\n");
  expectLamp(0, 255, 0);
  now = 9000;
  feed("\nRG\n R\nR \nR\r\r\nR\rG\nr\n");
  feed(std::string("R\0", 2) + "\n");
  feed(std::string(1024, 'R'));
  feed("G\n");
  expectLamp(0, 255, 0);
  checkAt(12000, 0, 255, 0, 0);  // Invalid serial input cannot delay the fade.
  checkAt(12700, 0, 0, 0, 0);

  connectPeer();
  statusAt(13000, "N");
  checkAt(13250, 0, 0, 0, 0);
  statusAt(14000, "G");
  expectLamp(0, 0, 255);
  now = 18000;
  // An empty prepared-write commit must not replay the preceding valid value.
  characteristic.callbacks->onWrite(&characteristic);
  for (const auto& invalid :
       {std::string(), std::string("RY"), std::string("R\n"), std::string("r"),
        std::string("?"), std::string("R\0", 2)}) {
    characteristic.write(invalid);
    loop();
  }
  feed("R\nY\nN\n");
  expectLamp(0, 0, 255);  // BLE owns colors until disconnect.
  checkAt(19000, 0, 0, 255, 0);
  checkAt(21500, 0, 0, 127, 0);
  checkAt(23999, 0, 0, 0, 0);
  checkAt(24000, 0, 0, 0, 0);
  const uint32_t first = UINT32_MAX - 5000;
  statusAt(first, "G");
  statusAt(first + 2000,
           "G");  // Same-byte heartbeat extends the deadline across wrap.
  checkAt(first + 7000, 0, 0, 255, 0);
  checkAt(first + 9500, 0, 0, 127, 0);
  checkAt(first + 11999, 0, 0, 0, 0);
  checkAt(first + 12000, 0, 0, 0, 0);
  disconnectPeer();
  loop();
  assert(advertising.active);
  const auto serialTime = now;
  feed("R\nG");
  expectLamp(255, 0, 0);
  connectPeer();
  disconnectPeer();
  loop();
  feed("\n");
  expectLamp(255, 0,
             0);  // Partial pre-BLE input cannot replay after disconnect.
  at(serialTime + 9999);
  now = serialTime + 10000;
  Serial.input.push_back('x');
  Serial.flood = true;
  loop();
  expectLamp(255, 0, 0, 0);
  at(serialTime + 10700);
  expectLamp(0, 0, 0, 0);
  connectPeer();
  statusAt(now, "G");
  at(now + 250);
  expectLamp(0, 0, 255);  // USB flood cannot starve BLE/expiry.
}

void pairingChecks() {
  buttonLevel = LOW;
  setup();
  assert(BLEDevice::security->onSecurityRequest());
  now = 60000;
  assert(!BLEDevice::security->onSecurityRequest());
  at(80000);
  assert(!BLEDevice::security
              ->onSecurityRequest());  // Held at boot needs release.
  const std::string reply =
      "broglow_pair identity=146393924524 "
      "service=7d2ea28a-f7bd-485a-bd9d-92ad6ecfe93e\n";
  Serial.output.clear();
  feed("INFO\r\n");
  assert(Serial.output.find(reply) != std::string::npos);
  feed("pair\nPAIR \n");
  feed(std::string("PAIR\0", 5) + "\n");
  assert(!BLEDevice::security->onSecurityRequest());
  mockBonds = {{{1, 2, 3, 4, 5, 6}}, {{2, 3, 4, 5, 6, 7}}};
  connectPeer();
  statusAt(81000, "G");
  at(81250);
  Serial.output.clear();
  feed("INFO\nPAIR\r\n");
  assert(Serial.output.find(reply) != std::string::npos);
  assert(BLEDevice::security->onSecurityRequest() && mockBonds.size() == 2);
  expectLamp(0, 0, 255);
  at(150000);
  assert(!BLEDevice::security->onSecurityRequest());
  buttonLevel = HIGH;
  loop();
  buttonLevel = LOW;
  const auto pressed = now;
  loop();
  at(pressed + 2999);
  assert(!BLEDevice::security->onSecurityRequest());
  at(pressed + 3000);
  assert(BLEDevice::security->onSecurityRequest());
  at(pressed + 9999);
  assert(mockBonds.size() == 2);
  at(pressed + 10000);
  assert(mockBonds.empty());
  assert(BLEDevice::security->onSecurityRequest());
  feed("R\n");
  expectLamp(255, 0, 0);  // Bond reset disconnects the old owner.
  buttonLevel = HIGH;
  loop();
  const uint32_t pairTime = UINT32_MAX - 30000;
  now = pairTime;
  feed("PAIR\n");
  now = pairTime + 59999;
  assert(BLEDevice::security->onSecurityRequest());
  ++now;
  assert(!BLEDevice::security->onSecurityRequest());
}

void bondIndicationChecks() {
  bondedBoot();
  const auto initial = bondCountReads;
  for (int i = 0; i < 60000; ++i) loop();
  assert(indication == Indication::Waiting && bondCountReads - initial == 60);
  mockBonds.clear();
  BLEDevice::gapHandler(ESP_GAP_BLE_REMOVE_BOND_DEV_COMPLETE_EVT, nullptr);
  loop();
  assert(indication == Indication::Unpaired);
  mockBonds = {{{1}}};
  BLEDevice::security->onAuthenticationComplete({true, 0});
  loop();
  assert(indication == Indication::Waiting);

  // Even if an event is lost, the serial diagnostic is live and the display
  // catches up at the next refresh, including across millis() wrap.
  at(UINT32_MAX - 500);
  mockBonds.clear();
  Serial.output.clear();
  feed("?\n");
  assert(Serial.output.find(" bonds=0 ") != std::string::npos);
  at(498);
  assert(indication == Indication::Waiting);
  at(499);
  assert(indication == Indication::Unpaired);
}

void indicationChecks() {
  constexpr int blue = BUILTIN_LED_BRIGHTNESS;
  setup();
  expectLamp(0, 0, 0, 0);
  checkAt(3000, 255, 0, 0, blue);
  checkAt(3100, 255, 0, 0, 0);
  checkAt(3250, 0, 255, 0, blue);
  checkAt(3500, 0, 0, 255, blue);
  checkAt(3750, 255, 0, 0, blue);
  checkAt(60000, 255, 255, 255, blue);
  checkAt(60999, 255, 255, 255, blue);
  checkAt(61000, 0, 0, 0, 0);
  checkAt(62000, 255, 255, 255, blue);
  mockBonds = {{{1, 2, 3, 4, 5, 6}}};
  checkAt(63000, 0, 0, 0, 0);
  for (uint32_t elapsed = 0; elapsed < 90000; elapsed += 50) {
    checkAt(63000 + elapsed, 0, 0, 0, 0);
    assert(indication == Indication::Waiting && advertising.active);
  }
  connectPeer();
  BLEDevice::security->onAuthenticationComplete({true, 0});
  checkAt(154000, 0, 0, 0, 0);  // Connection/encryption alone does not confirm.
  statusAt(155000, "N");
  expectLamp(255, 255, 255, blue);
  statusAt(155001, "N");
  expectLamp(255, 255, 255, blue);
  statusAt(155050, "G");
  expectLamp(255, 255, 255, blue);
  statusAt(155249, "R");
  expectLamp(255, 255, 255, blue);
  checkAt(155250, 255, 0, 0, blue);
  statusAt(157249, "R");
  expectLamp(255, 0, 0, 0);
  checkAt(158249, 255, 0, 0,
          blue);  // Heartbeats do not restart the builtin pattern.
  feed("PAIR\n");
  expectLamp(255, 0, 0);
  checkAt(162249, 255, 0, 0, blue);
  checkAt(164749, 127, 0, 0, blue / 2);
  checkAt(167249, 0, 0, 0, 0);
  checkAt(197249, 0, 0, 0,
          0);  // Connected stale status stays dark, even in pairing mode.
  statusAt(197250, "N");
  expectLamp(0, 0, 0, 0);  // No repeated confirmation.
  disconnectPeer();
  loop();
  expectLamp(0, 0, 0, 0);
  for (unsigned pulses = 1; pulses <= 3; ++pulses) {
    const auto time = 200000 + pulses * 4000;
    now = time;
    feed(std::string(1, "GYR"[pulses - 1]) + "\n");
    const int r = pulses == 3 ? 255 : 0, y = pulses == 2 ? 255 : 0,
              g = pulses == 1 ? 255 : 0;
    expectLamp(r, y, g, blue);
    checkAt(time + 100, r, y, g, 0);
    checkAt(time + 250, r, y, g, pulses >= 2 ? blue : 0);
    checkAt(time + 500, r, y, g, pulses == 3 ? blue : 0);
    checkAt(time + 600, r, y, g, 0);
    checkAt(time + 3000, r, y, g, blue);
  }
  now = 220000;
  feed("N\nPAIR\n");
  expectLamp(0, 0, 0, 0);
  connectPeer();
  statusAt(221000, "N");
  expectLamp(0, 0, 0, 0);
  disconnectPeer();
  loop();
  expectLamp(0, 0, 0, 0);
  connectPeer();
  statusAt(222000, "N");
  BLEDevice::security->onAuthenticationComplete({false, 5});
  loop();
  expectLamp(0, 0, 0, 0);
  disconnectPeer();
  connectPeer();
  characteristic.write("G");
  disconnectPeer();
  connectPeer();
  loop();
  expectLamp(0, 0, 0, 0);
  now = 300000;
  characteristic.write("N");
  checkAt(309900, 0, 0, 0, 0);
  checkAt(310000, 0, 0, 0,
          0);  // A delayed first write still expires at receipt +10s.
}

// Queue hooks are only a stimulus seam for callbacks arriving inside loop().
void brightnessBeforeStatus(QueueHandle_t queue) {
  if (queue != bleStatuses) return;
  queueReceiveHook = nullptr;
  brightnessCharacteristic.write(std::string(1, '\x19'));
  characteristic.write("R");
}
void brightnessChecks() {
  bondedBoot();
  connectPeer();
  brightnessAt(100, 50);
  expectLamp(0, 0, 0, 0);
  for (const auto& bytes : {std::string(), std::string("50"),
                            std::string(1, '\x65'), std::string(1, '\xff')}) {
    brightnessCharacteristic.write(bytes);
    loop();
  }
  statusAt(1000, "N");
  expectLamp(128, 128, 128, BUILTIN_LED_BRIGHTNESS / 2);
  statusAt(1001, "G");
  at(1250);
  expectLamp(0, 0, 128);
  brightnessAt(3000, 0);
  expectLamp(0, 0, 0, 0);
  brightnessAt(4000, 100);
  expectLamp(0, 0, 255);
  checkAt(6001, 0, 0, 255, 0);
  brightnessAt(10000, 50);
  expectLamp(0, 0, 25);
  at(11000);
  expectLamp(0, 0, 0, 0);
  checkAt(11001, 0, 0, 0, 0);  // Brightness never delays status expiry.
  disconnectPeer();
  connectPeer();
  statusAt(13000, "G");
  expectLamp(
      0, 0, 128,
      BUILTIN_LED_BRIGHTNESS / 2);  // Applied preference survives disconnect.
  brightnessCharacteristic.write(std::string(1, '\x4d'));
  disconnectPeer();
  connectPeer();
  statusAt(14000, "G");
  expectLamp(0, 0, 128,
             BUILTIN_LED_BRIGHTNESS / 2);  // Obsolete preference is rejected.
  disconnectPeer();
  connectPeer();
  now = 15000;
  queueReceiveHook = brightnessBeforeStatus;
  loop();
  expectLamp(64, 0, 0,
             BUILTIN_LED_BRIGHTNESS / 4);  // Preference precedes first status.
  disconnectPeer();
  loop();
  expectLamp(64, 0, 0);
  checkAt(16501, 32, 0, 0, BUILTIN_LED_BRIGHTNESS / 8);
  checkAt(18001, 0, 0, 0, 0);
  connectPeer();
  brightnessAt(26000, 0);
  statusAt(27000, "N");
  expectLamp(0, 0, 0, 0);
  disconnectPeer();
  loop();
  checkAt(37000, 0, 0, 0, 0);
  checkAt(67000, 0, 0, 0, 0);
  feed("PAIR\n");
  expectLamp(0, 0, 0, 0);
  mockBonds.clear();
  checkAt(128000, 0, 0, 0, 0);
}

void fadeChecks() {
  bondedBoot();
  connectPeer();
  brightnessAt(100, 50);
  for (unsigned color = 0; color < 3; ++color) {
    const uint32_t time = 1000 + color * 20000;
    statusAt(time, std::string(1, "RYG"[color]));
    at(time + 250);
    const int r = color == 0 ? 128 : 0, y = color == 1 ? 128 : 0,
              g = color == 2 ? 128 : 0;
    checkAt(time + 4999, r, y, g, 0);
    checkAt(time + 5000, r, y, g, 0);
    Serial.output.clear();
    feed("?\n");
    assert(Serial.output.find(std::string("state=") + "RYG"[color]) !=
           std::string::npos);
    assert(Serial.output.find("mode=fading") != std::string::npos);
    checkAt(time + 7500, r ? 64 : 0, y ? 64 : 0, g ? 64 : 0, 0);
    unsigned previous = 64;
    for (uint32_t elapsed = 7501; elapsed < 10000; elapsed += 37) {
      at(time + elapsed);
      const auto duty = pinDuty(color == 2 ? 3 : color);
      assert(duty <= previous);
      previous = duty;
    }
    checkAt(time + 10000, 0, 0, 0, 0);
    checkAt(time + 15000, 0, 0, 0, 0);
  }

  disconnectPeer();
  connectPeer();
  statusAt(61000, "R");
  checkAt(65999, 128, 0, 0, 0);
  checkAt(66000, 128, 0, 0, 0);
  checkAt(68500, 64, 0, 0, 0);
  statusAt(68501, "R");
  expectLamp(128, 0, 0,
             0);  // Same-color heartbeat restores configured brightness.
  brightnessAt(68600, 75);
  expectLamp(191, 0, 0, 0);
  checkAt(73501, 191, 0, 0, 0);
  checkAt(76001, 95, 0, 0, 0);
  disconnectPeer();
  connectPeer();
  statusAt(76002, "G");
  expectLamp(0, 0, 191, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  checkAt(83502, 0, 0, 95, BUILTIN_LED_BRIGHTNESS * 3 / 8);
  checkAt(86002, 0, 0, 0, 0);
  disconnectPeer();
  connectPeer();
  statusAt(87001, "Y");
  expectLamp(0, 191, 0, BUILTIN_LED_BRIGHTNESS * 3 / 4);

  brightnessAt(88000, 0);
  statusAt(88001, "G");
  checkAt(93001, 0, 0, 0, 0);
  checkAt(95501, 0, 0, 0, 0);
  statusAt(95502, "R");
  expectLamp(0, 0, 0, 0);
  checkAt(105502, 0, 0, 0, 0);

  brightnessAt(110000, 100);
  statusAt(111000, "R");
  checkAt(116000, 255, 0, 0, BUILTIN_LED_BRIGHTNESS);
  checkAt(118500, 127, 0, 0, BUILTIN_LED_BRIGHTNESS / 2);
  statusAt(118501, "N");
  expectLamp(0, 0, 0,
             0);  // An explicit off cancels a visible fade immediately.
  checkAt(121000, 0, 0, 0, 0);
  checkAt(128501, 0, 0, 0, 0);  // Expiring an off status stays dark.
  const uint32_t wrap = UINT32_MAX - 7500;
  statusAt(wrap, "R");
  checkAt(wrap + 4999, 255, 0, 0, 0);
  checkAt(wrap + 5000, 255, 0, 0, 0);
  checkAt(wrap + 7500, 127, 0, 0, 0);
  checkAt(wrap + 10000, 0, 0, 0, 0);
  statusAt(20000, "G");
  checkAt(31000, 0, 0, 0, 0);  // A delayed loop cannot replay an expired fade.
}

void disconnectFadeChecks() {
  bondedBoot();
  connectPeer();
  brightnessAt(100, 50);
  statusAt(1000, "G");
  checkAt(1999, 0, 0, 128, 0);
  now = 2000;
  disconnectPeer();
  expectLamp(0, 0, 128, 0);  // Callbacks only queue changes for the renderer.
  loop();
  expectLamp(0, 0, 128, 0);
  checkAt(3500, 0, 0, 64, 0);
  connectPeer();
  at(3501);
  expectLamp(0, 0, 63, 0);  // A connection alone cannot restore the old status.
  characteristic.write("RY");
  loop();
  expectLamp(0, 0, 63, 0);  // Invalid status cannot interrupt the fade.
  brightnessAt(3600, 75);
  statusAt(3700, "Y");
  expectLamp(0, 191, 0, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  checkAt(5000, 0, 191, 0, 0);

  now = 6000;
  disconnectPeer();
  loop();
  expectLamp(0, 191, 0, 0);
  checkAt(7500, 0, 95, 0, 0);
  checkAt(9000, 0, 0, 0, 0);
  checkAt(39000, 0, 0, 0, 0);
  checkAt(39100, 0, 0, 0, 0);
  connectPeer();
  checkAt(40000, 0, 0, 0, 0);
  statusAt(40001, "R");
  expectLamp(191, 0, 0, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  checkAt(40999, 191, 0, 0, 0);
  now = 41000;
  disconnectPeer();
  loop();
  checkAt(42500, 95, 0, 0, 0);
  connectPeer();
  statusAt(42501, "N");
  expectLamp(0, 0, 0, 0);

  brightnessAt(43000, 0);
  statusAt(43001, "G");
  now = 44000;
  disconnectPeer();
  loop();
  checkAt(45000, 0, 0, 0, 0);
  connectPeer();
  brightnessAt(45500, 50);
  expectLamp(0, 0, 0, 0);
  statusAt(45501, "G");
  expectLamp(0, 0, 128, BUILTIN_LED_BRIGHTNESS / 2);

  const uint32_t drop = UINT32_MAX - 1000;
  statusAt(drop - 500, "R");
  checkAt(drop - 1, 128, 0, 0, 0);
  now = drop;
  disconnectPeer();
  loop();
  expectLamp(128, 0, 0, 0);
  checkAt(drop + 1500, 64, 0, 0, 0);
  checkAt(drop + 3000, 0, 0, 0, 0);

  connectPeer();
  statusAt(10000, "G");
  checkAt(10999, 0, 0, 128, 0);
  now = 11000;
  disconnectPeer();
  connectPeer();
  loop();  // Even coalesced connection events must start the fade.
  checkAt(12500, 0, 0, 64, 0);
  disconnectPeer();
  connectPeer();
  loop();
  checkAt(14000, 0, 0, 0, 0);  // Repeated link loss cannot restart the fade.
  statusAt(14001, "Y");
  expectLamp(0, 128, 0, BUILTIN_LED_BRIGHTNESS / 2);
  statusAt(20000, "G");
  checkAt(20999, 0, 0, 128, 0);
  now = 21000;
  disconnectPeer();
  checkAt(25000, 0, 0, 0, 0);  // A delayed loop cannot replay a completed fade.
  feed("PAIR\n");
  connectPeer();
  checkAt(26000, 0, 0, 0, 0);
  checkAt(27000, 0, 0, 0,
          0);  // An open pairing window cannot relight recovery.
  statusAt(28000, "N");
  expectLamp(0, 0, 0, 0);
  now = 29000;
  disconnectPeer();
  loop();
  const uint32_t waitingAt = pairingStarted.load() + PAIRING_MS;
  at(waitingAt);
  for (uint32_t elapsed = 0; elapsed <= 180000; elapsed += 50) {
    checkAt(waitingAt + elapsed, 0, 0, 0, 0);
    assert(indication == Indication::Waiting && advertising.active);
  }
  connectPeer();
  statusAt(waitingAt + 180001, "N");
  expectLamp(0, 0, 0, 0);
  statusAt(waitingAt + 180002, "G");
  expectLamp(0, 0, 128, BUILTIN_LED_BRIGHTNESS / 2);

  // A disconnect during the stale fade cannot push its deadline back.
  const uint32_t sent = UINT32_MAX - 9500;
  statusAt(sent, "R");
  at(sent + 4999);
  at(sent + 5000);
  checkAt(sent + 8999, 25, 0, 0, 0);
  now = sent + 9000;
  disconnectPeer();
  checkAt(sent + 9500, 12, 0, 0, 0);
  checkAt(sent + 10000, 0, 0, 0, 0);
  assert(indication == Indication::Waiting);
}

void startupChecks(bool live) {
  mockBonds = {{{1, 2, 3, 4, 5, 6}}};
  setup();
  checkAt(0, 0, 0, 0, 0);
  if (live) {
    connectPeer();
    brightnessAt(100, 50);
    statusAt(200, "N");
    previewAt(300, 75);
    checkAt(750, 128, 128, 128, BUILTIN_LED_BRIGHTNESS / 2);
    checkAt(1500, 0, 0, 0, 0);
    checkAt(2250, 128, 128, 128, BUILTIN_LED_BRIGHTNESS / 2);
    statusAt(2900, "Y");
    checkAt(3000, 0, 128, 0,
            0);  // Latest status, no deferred connection flash.
    return;
  }
  now = 100;
  feed("G\n");  // Serial remains responsive throughout startup.
  for (uint32_t cycle : {0, 1500}) {
    at(cycle + 375);
    const auto rising = pinDuty(0);
    assert(rising > 0 && rising < 255);
    expectLamp(rising, rising, rising,
               std::lround(rising * BUILTIN_LED_BRIGHTNESS / 255));
    checkAt(cycle + 750, 255, 255, 255, BUILTIN_LED_BRIGHTNESS);
    at(cycle + 1125);
    const auto falling = pinDuty(0);
    assert(falling > 0 && falling < 255);
    expectLamp(falling, falling, falling,
               std::lround(falling * BUILTIN_LED_BRIGHTNESS / 255));
    at(cycle + 1499);
    assert(pinDuty(0) < falling && pinDuty(0) < 5);
    if (cycle == 0) checkAt(1500, 0, 0, 0, 0);
  }
  checkAt(3000, 0, 0, 255, 0);
}

void previewChecks() {
  bondedBoot();
  connectPeer();
  brightnessAt(100, 25);
  previewAt(150, 75);
  expectLamp(0, 0, 0, 0);  // A preview needs a fresh, confirmed connection.
  statusAt(200, "G");
  at(450);
  expectLamp(0, 0, 64);
  previewAt(1000, 75);
  expectLamp(191, 191, 191, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  brightnessAt(1200, 50);
  expectLamp(191, 191, 191, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  statusAt(1500, "R");
  expectLamp(191, 191, 191, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  previewAt(2000, 75);  // Equal values still refresh the two-second preview.
  checkAt(3999, 191, 191, 191, BUILTIN_LED_BRIGHTNESS * 3 / 4);
  checkAt(4000, 128, 0, 0, 0);
  now = 4100;
  brightnessCharacteristic.write(std::string("\0\1", 2));
  brightnessAt(4100, 100);  // A queued saved setting must not erase a preview.
  expectLamp(0, 0, 0, 0);
  checkAt(6099, 0, 0, 0, 0);
  checkAt(6100, 255, 0, 0, 0);
  previewAt(6150, 100);
  expectLamp(255, 255, 255, BUILTIN_LED_BRIGHTNESS);
  statusAt(6200, "G");
  previewAt(6300, 50);
  now = 6400;
  assert(!brightnessCharacteristic.write(std::string("\x64\1", 2), false));
  for (const auto& bytes :
       {std::string(), std::string("\x64\0", 2), std::string("\x64\3", 2),
        std::string("\x65\1", 2), std::string("\xff\1", 2),
        std::string("\x64\1\1", 3)}) {
    brightnessCharacteristic.write(bytes);
    loop();
  }
  checkAt(8299, 128, 128, 128, BUILTIN_LED_BRIGHTNESS / 2);
  checkAt(8300, 0, 0, 255, 0);
  previewAt(16150, 50);
  checkAt(16199, 128, 128, 128, BUILTIN_LED_BRIGHTNESS / 2);
  checkAt(16200, 0, 0, 0, 0);  // Preview never extends the status deadline.
  previewAt(17000, 50);
  expectLamp(0, 0, 0, 0);
  statusAt(18000, "N");
  previewAt(18100, 50);
  expectLamp(128, 128, 128, BUILTIN_LED_BRIGHTNESS / 2);
  disconnectPeer();
  loop();
  expectLamp(0, 0, 0, 0);
  connectPeer();
  statusAt(18500, "G");
  at(18750);
  expectLamp(0, 0, 255);  // The preceding connection's preview cannot reappear.
  now = 19000;
  brightnessCharacteristic.write(std::string("\x4b\1", 2));
  disconnectPeer();
  connectPeer();
  statusAt(19001, "G");
  expectLamp(0, 0, 255, BUILTIN_LED_BRIGHTNESS);
  checkAt(19251, 0, 0, 255, 0);
  now = 19500;
  brightnessCharacteristic.write(std::string("\x19\1", 2));
  checkAt(21500, 0, 0, 255,
          -1);  // Expiry starts at receipt, not loop delivery.
  const uint32_t receipt = UINT32_MAX - 500;
  statusAt(receipt - 500, "G");
  previewAt(receipt, 25);
  checkAt(receipt + 1999, 64, 64, 64, BUILTIN_LED_BRIGHTNESS / 4);
  checkAt(receipt + 2000, 0, 0, 255, -1);
  checkAt(receipt + 4500, 0, 0, 255, 0);
  checkAt(receipt + 7000, 0, 0, 127, 0);
  checkAt(receipt + 9500, 0, 0, 0, 0);
}

void identifyChecks() {
  bondedBoot();
  connectPeer();
  brightnessAt(100, 0);
  previewAt(150, 100, 2);
  expectLamp(0, 0, 0, 0);  // Identify also requires a confirmed connection.
  statusAt(200, "G");
  previewAt(1000, 100, 2);
  for (uint32_t step = 0; step < 9; ++step) {
    const uint32_t time = 1000 + step * 100;
    const int red = step % 3 == 0 ? 255 : 0;
    const int yellow = step % 3 == 1 ? 255 : 0;
    const int green = step % 3 == 2 ? 255 : 0;
    checkAt(time, red, yellow, green, BUILTIN_LED_BRIGHTNESS);
    if (step == 3) {
      statusAt(time + 40, "R");
      brightnessAt(time + 60, 50);
    }
    checkAt(time + 99, red, yellow, green, 0);
  }
  checkAt(
      1900, 128, 0, 0,
      BUILTIN_LED_BRIGHTNESS / 2);  // Restore the latest status and brightness.
  previewAt(4000, 100, 2);
  checkAt(4199, 0, 255, 0, 0);
  previewAt(4500, 100, 2);  // Repeated requests restart at red.
  expectLamp(255, 0, 0, BUILTIN_LED_BRIGHTNESS);
  now = 4600;
  assert(!brightnessCharacteristic.write(std::string("\x64\2", 2), false));
  for (const auto& bytes :
       {std::string(), std::string("\x64\0", 2), std::string("\x64\3", 2),
        std::string("\x65\2", 2), std::string("\xff\2", 2),
        std::string("\x64\2\2", 3)}) {
    brightnessCharacteristic.write(bytes);
    loop();
  }
  checkAt(4700, 0, 0, 255, BUILTIN_LED_BRIGHTNESS);
  checkAt(5399, 0, 0, 255, 0);
  checkAt(5400, 128, 0, 0, 0);
  previewAt(7000, 100, 2);
  disconnectPeer();
  loop();
  expectLamp(0, 0, 0, 0);  // Disconnect cancels the scan immediately.
  connectPeer();
  statusAt(7200, "N");
  checkAt(7450, 0, 0, 0, 0);
  now = 7500;
  brightnessCharacteristic.write(std::string("\x64\2", 2));
  disconnectPeer();
  connectPeer();
  statusAt(7501, "G");
  checkAt(7751, 0, 0, 128, 0);  // An obsolete queued scan cannot reappear.
  statusAt(8000, "G");
  previewAt(8100, 100, 2);
  previewAt(8200, 25);
  checkAt(10199, 64, 64, 64, BUILTIN_LED_BRIGHTNESS / 4);
  checkAt(10200, 0, 0, 128, 0);  // A brightness preview replaces the scan.
  now = 12000;
  brightnessCharacteristic.write(std::string("\x64\2", 2));
  checkAt(12900, 0, 0, 128, -1);  // Scan expiry starts at receipt.
  previewAt(17750, 100, 2);
  checkAt(17999, 0, 0, 255, 0);
  checkAt(18000, 0, 0, 0, 0);  // Identify cannot extend status freshness.
  previewAt(18100, 100, 2);
  expectLamp(0, 0, 0, 0);
  statusAt(19000, "N");
  previewAt(19100, 100, 2);
  BLEDevice::security->onAuthenticationComplete({false, 5});
  loop();
  expectLamp(0, 0, 0, 0);
  const uint32_t receipt = UINT32_MAX - 500;
  statusAt(receipt - 500, "G");
  previewAt(receipt, 25, 2);
  checkAt(receipt + 899, 0, 0, 64, 0);
  checkAt(receipt + 900, 0, 0, 128, -1);
}

void connectDuringStatusRead(QueueHandle_t queue) {
  if (queue != bleStatuses) return;
  queueReceiveHook = nullptr;
  connectPeer();
  characteristic.write("G");
}
char disconnectStatus = 'R';
void disconnectDuringStatusRead(QueueHandle_t queue) {
  if (queue != bleStatuses) return;
  queueReceiveHook = nullptr;
  characteristic.write(std::string(1, disconnectStatus));
  disconnectPeer();
}
void connectBeforeSerialRead() {
  serialAvailableHook = nullptr;
  connectPeer();
}
void callbackRaceChecks() {
  bondedBoot();
  Serial.input = {'R', '\n'};
  now = 1000;
  queueReceiveHook = connectDuringStatusRead;
  loop();
  at(1250);
  expectLamp(0, 0, 255);
  queueReceiveHook = disconnectDuringStatusRead;
  loop();
  expectLamp(0, 0,
             255);  // A queued pre-disconnect color cannot replace the fade.
  connectPeer();
  statusAt(2000, "G");
  disconnectStatus = 'N';
  queueReceiveHook = disconnectDuringStatusRead;
  loop();
  expectLamp(0, 0, 0, 0);  // Acknowledged shutdown also survives disconnect.
  Serial.input = {'R', '\n'};
  serialAvailableHook = connectBeforeSerialRead;
  loop();
  expectLamp(0, 0, 0, 0);  // Live BLE ownership already blocks USB.
}

void fadeBrightnessChecks() {
  bondedBoot();
  connectPeer();
  statusAt(1000, "R");
  checkAt(5999, 255, 0, 0, 0);
  brightnessAt(6000, 25);
  expectLamp(64, 0, 0,
             0);  // A brightness edit at fade entry cannot flash at 100%.
  checkAt(8500, 32, 0, 0, 0);
  statusAt(8501, "G");
  expectLamp(0, 0, 64, BUILTIN_LED_BRIGHTNESS / 4);

  brightnessAt(9000, 100);
  checkAt(9999, 0, 0, 255, 0);
  now = 10000;
  brightnessCharacteristic.write(std::string(1, '\x19'));
  disconnectStatus = 'G';
  queueReceiveHook = disconnectDuringStatusRead;
  loop();  // Brightness applies before the disconnect is synchronized.
  expectLamp(0, 0, 64, 0);
  checkAt(11500, 0, 0, 32, 0);
  checkAt(13000, 0, 0, 0, 0);
  connectPeer();
  statusAt(13001, "R");
  expectLamp(64, 0, 0, BUILTIN_LED_BRIGHTNESS / 4);

  // The host sends brightness before status. Never brighten the old color.
  brightnessAt(14000, 10);
  now = 15000;
  disconnectPeer();
  loop();
  checkAt(15499, 21, 0, 0, 0);
  connectPeer();
  brightnessAt(15500, 100);
  expectLamp(21, 0, 0, 0);
  brightnessAt(15501, 0);
  brightnessAt(15502, 100);
  expectLamp(0, 0, 0, 0);
  statusAt(15503, "G");
  expectLamp(0, 0, 255, BUILTIN_LED_BRIGHTNESS);

  // Preview and Identify can cover the instant the watchdog starts fading.
  for (uint8_t mode : {1, 2}) {
    const uint32_t sent = 20000 * mode;
    brightnessAt(sent, 25);
    statusAt(sent, "R");
    at(sent + 4499);
    previewAt(sent + 4500, 0, mode);
    brightnessAt(sent + 5200, 100);
    checkAt(sent + 6500, 44, 0, 0, 0);
    checkAt(sent + 10000, 0, 0, 0, 0);
  }
}

void nameChecks() {
  bondedBoot();
  const auto identityData = advertising.advertisement.manufacturer;
  const auto factoryName = BLEDevice::name;
  connectPeer();
  statusAt(1000, "G");
  at(1250);
  assert(!nameCharacteristic.write("Home", false));
  loop();
  assert(BLEDevice::name == factoryName && nameCommits == 0);
  nameCharacteristic.write("Home");
  loop();
  assert(BLEDevice::name == "BroGlow Home");
  assert(advertising.scanResponse.name == BLEDevice::name);
  assert(!advertising.active && bleLinkConnected.load());
  assert(advertising.advertisement.manufacturer == identityData);
  assert(storedLampName == "Home" && nameCommits == 1);
  expectLamp(0, 0, 255);
  nameCharacteristic.write("Home");
  loop();
  assert(nameCommits == 1);
  nameCharacteristic.callbacks->onWrite(&nameCharacteristic);
  loop();
  assert(nameCommits == 1);  // An empty prepared write cannot replay a rename.
  for (const auto& invalid :
       {std::string(), std::string(22, 'a'), std::string("a\0b", 3),
        std::string("a\nb"), std::string("\x7f"), std::string("\xc2\x80"),
        std::string("\x80"), std::string("\xc0\xaf"),
        std::string("\xe0\x80\xaf"), std::string("\xed\xa0\x80"),
        std::string("\xf4\x90\x80\x80"), std::string("\xe5\xae")}) {
    nameCharacteristic.write(invalid);
    loop();
    assert(BLEDevice::name == "BroGlow Home" && nameCommits == 1);
  }
  nameStorageFails = true;
  nameCharacteristic.write("Office");
  loop();
  assert(BLEDevice::name == "BroGlow Home" && storedLampName == "Home");
  nameStorageFails = false;
  nameApplyFails = true;
  nameCharacteristic.write("Office");
  loop();
  assert(BLEDevice::name == "BroGlow Home" && storedLampName == "Office");
  nameApplyFails = false;
  nameCharacteristic.write("Home");
  loop();
  assert(storedLampName == "Home");  // Reverting must survive reboot.
  nameApplyFails = true;
  nameCharacteristic.write("Office");
  loop();
  const int committed = nameCommits;
  nameApplyFails = false;
  nameCharacteristic.write("Office");
  loop();
  assert(BLEDevice::name == "BroGlow Office" && nameCommits == committed);
  nameCharacteristic.write("Home");
  loop();
  nameCharacteristic.write("Old connection");
  disconnectPeer();
  connectPeer();
  loop();
  assert(BLEDevice::name == "BroGlow Home");
  nameCharacteristic.write("Дом 🏠");
  disconnectPeer();
  loop();  // Preserve a valid same-connection write already acknowledged.
  assert(BLEDevice::name == "BroGlow Дом 🏠" && advertising.active);
  connectPeer();
  nameCharacteristic.write(std::string(21, 'a'));
  loop();
  assert(BLEDevice::name.size() == 29 &&
         advertising.scanResponse.getPayload().size() == 31);
  setup();  // A new boot reloads the NVS name without the Mac.
  assert(BLEDevice::name == "BroGlow " + std::string(21, 'a'));
  connectPeer();
  nameCharacteristic.write(std::string(1, '\0'));
  loop();
  assert(BLEDevice::name == factoryName && storedLampName.empty());
  setup();
  assert(BLEDevice::name == factoryName);
  storedLampName = std::string(22, 'x');
  setup();
  assert(BLEDevice::name == factoryName);
  storedLampName = "\xc0\xaf";
  setup();
  assert(BLEDevice::name == factoryName && mockBonds.size() == 1);
}

void serviceChangeChecks(bool modeFailure) {
  mockChangeModeResult = modeFailure ? 255 : 0;
  bondedBoot();
  esp_ble_gatts_cb_param_t parameters{};
  const uint8_t address[] = {0xaa, 0x12, 0x34, 0x56, 0x78, 0xbb};
  std::memcpy(parameters.connect.remote_bda, address, sizeof(address));
  assert(BLEDevice::gattsHandler != nullptr);
  BLEDevice::gattsHandler(ESP_GATTS_CONNECT_EVT, 7, &parameters);
  if (modeFailure)
    assert(mockChangeRequests == 0);
  else {
    assert(mockChangeRequests > 0 && mockChangeInterface == 7);
    assert(std::memcmp(mockChangeAddress, address, sizeof(address)) == 0);
  }
  assert(mockBonds.size() == 1 && !BLEDevice::security->onSecurityRequest());
}
// A pseudo-address and an identity address for each of two bonded Macs.
// All links deliberately reuse the same conn_id.
void schemaBoot() {
  bondedBoot();
  mockBonds = {{{0x41}, {ESP_BLE_ID_KEY_MASK, {{1}, BLE_ADDR_TYPE_PUBLIC}}},
               {{0x42}, {ESP_BLE_ID_KEY_MASK, {{2}, BLE_ADDR_TYPE_PUBLIC}}}};
}
uint8_t connectedAddress = 0;
void join(uint8_t address, bool expectRequest) {
  if (bleLinkConnected) disconnectPeer();
  connectPeer();
  esp_ble_gatts_cb_param_t p{};
  p.connect.conn_id = 42;
  p.connect.remote_bda[0] = address;
  connectedAddress = address;
  const unsigned before = mockChangeRequests;
  BLEDevice::gattsHandler(ESP_GATTS_CONNECT_EVT, 7, &p);
  assert(mockChangeRequests == before + expectRequest);
  if (expectRequest) assert(mockChangeAddress[0] == address);
}
void auth(uint8_t address) {
  BLEDevice::security->onAuthenticationComplete({true, 0, {address}});
}
std::string challenge() {
  esp_ble_gatts_cb_param_t p{};
  p.read.conn_id = 42;
  p.read.bda[0] = connectedAddress;
  schemaCharacteristic.callbacks->onRead(&schemaCharacteristic, &p);
  return schemaCharacteristic.value;
}
void initialWrites() {
  brightnessCharacteristic.write(std::string(1, 80));
  characteristic.write("G");
  nameCharacteristic.write(std::string(1, '\0'));
}
std::string reply() {
  initialWrites();
  auto bytes = challenge();
  assert(bytes.size() == 10 && bytes[0] == '?' && bytes[1] == 1);
  bytes[0] = '!';
  return bytes;
}
void answer(std::string bytes, bool prepared = false, uint16_t conn = 42) {
  esp_ble_gatts_cb_param_t p{};
  p.write.conn_id = conn;
  p.write.bda[0] = connectedAddress;
  p.write.handle = schemaCharacteristic.getHandle();
  p.write.need_rsp = true;
  p.write.is_prep = prepared;
  p.write.len = bytes.size();
  p.write.value = reinterpret_cast<uint8_t*>(bytes.data());
  BLEDevice::gattsHandler(ESP_GATTS_WRITE_EVT, 7, &p);
}
void schemaAckChecks() {
  schemaBoot();
  join(0x41, true);
  initialWrites();
  assert(challenge().empty());
  join(0x41, true);
  auth(1);
  brightnessCharacteristic.write(std::string(1, 80));
  characteristic.write("G");
  nameCharacteristic.write("");
  assert(challenge().empty());  // the empty name never reached the name queue
  const auto first = reply();
  answer(first);
  answer(first);
  assert(schemaAcks == 1 && acceptedStatuses == 0 && nameCommits == 0);
  join(2, true);
  auth(0x42);
  answer(reply());
  join(1, false);
  auth(1);
  const auto second = reply();
  assert(first != second);
  answer(first);   // previous generation, same conn_id
  answer(second);  // each challenge gets only one attempt
  join(0x41, true);
  join(0x42, false);  // the other Mac still had its own confirmation
  auth(2);
  brightnessAt(10, 80);
  statusAt(20, "G");  // old app: no explicit confirmation
  join(2, true);
  auth(2);
  answer(reply());
  join(2, false);
  join(2, true);  // interrupted before authentication
  assert(serviceChangeSkips == 3 && schemaAcks == 3);
  feed("?\n");
  assert(Serial.output.find(
             "gatt_schema=1 gatt_schema_acks=3 gatt_change_skips=3") !=
         std::string::npos);
}

void newBondChecks() {
  schemaBoot();
  openPairing();
  join(0x43, true);  // no record yet
  BLEDevice::gapHandler(ESP_GAP_BLE_KEY_EVT, nullptr);
  mockBonds.push_back(
      {{0x43}, {ESP_BLE_ID_KEY_MASK, {{0xc3}, BLE_ADDR_TYPE_RANDOM}}});
  auth(0xc3);
  answer(reply());
  now += PAIRING_MS;
  join(0xc3, false);
  auth(0x43);
  answer(reply());
  // Without a PID, even a matching stored address is insufficient.
  mockBonds.back().bond_key.key_mask = 0;
  join(0x43, true);
  auth(0x43);
  initialWrites();
  assert(challenge().empty());
  mockBonds.back().bond_key.key_mask = ESP_BLE_ID_KEY_MASK;
  join(0x43, true);
  auth(0x43);
  answer(reply());
  BLEDevice::security->onAuthenticationComplete({false, 5, {0x43}});
  join(0x43, true);
}

void schemaFallbackChecks() {
  schemaBoot();
  join(1, true);
  auth(1);
  auto bad = reply();
  ++bad[1];  // different layout, same brightness UUID
  answer(bad);
  answer(challenge());  // raw echo
  answer(reply().substr(0, 9));
  answer(reply(), true);
  answer(reply(), false, 43);
  auto wrongMac = reply();
  connectedAddress = 2;
  answer(wrongMac);
  connectedAddress = 1;
  auto expired = reply();
  now += 3000;
  answer(expired);
  auto late = reply();
  disconnectPeer();
  answer(late);
  assert(schemaAcks == 0);
  join(1, true);
  auth(2);  // mismatched peer
  initialWrites();
  assert(challenge().empty());
  join(1, true);
  auth(1);
  answer(reply());
  join(0x45, true);  // unresolved RPA
  auth(0x45);
  initialWrites();
  assert(challenge().empty());
  join(1, true);
  auth(1);
  answer(reply());
  bondListFails = true;
  join(1, true);
  bondListFails = false;
  mockBonds.push_back(mockBonds.front());
  mockBonds.back().bd_addr[0] = 0x43;
  join(0x41, true);
  auth(0x41);
  initialWrites();
  assert(challenge().empty());  // ambiguous
  mockBonds.pop_back();
  join(1, true);
  auth(1);
  answer(reply());
  BLEDevice::gapHandler(ESP_GAP_BLE_REMOVE_BOND_DEV_COMPLETE_EVT, nullptr);
  join(1, true);
  auth(1);
  answer(reply());
  BLEDevice::gapHandler(ESP_GAP_BLE_KEY_EVT, nullptr);
  join(1, true);
  auth(1);
  answer(reply());
  esp_ble_gatts_cb_param_t event{};
  event.service_change.status = 5;  // late failure can only invalidate
  BLEDevice::gattsHandler(ESP_GATTS_SEND_SERVICE_CHANGE_EVT, 7, &event);
  mockChangeRequestResult = -1;
  join(1, true);
  auth(1);
  initialWrites();
  assert(challenge().empty());
  mockChangeRequestResult = ESP_OK;
  event.service_change.status = ESP_GATT_OK;
  BLEDevice::gattsHandler(ESP_GATTS_SEND_SERVICE_CHANGE_EVT, 7, &event);
  join(1, true);
  auth(1);
  answer(reply());
  openPairing();
  now += PAIRING_MS;
  join(1, true);
  auth(1);
  answer(reply());
  resetBonds();
  assert(mockBonds.empty());
  join(1, true);
}
int main(int argc, char** argv) {
  assert(argc == 2);
  const std::string scenario = argv[1];
  if (scenario == "protocol")
    protocolChecks();
  else if (scenario == "pairing")
    pairingChecks();
  else if (scenario == "bond-indication")
    bondIndicationChecks();
  else if (scenario == "indications")
    indicationChecks();
  else if (scenario == "brightness")
    brightnessChecks();
  else if (scenario == "fade")
    fadeChecks();
  else if (scenario == "disconnect-fade")
    disconnectFadeChecks();
  else if (scenario == "fade-brightness")
    fadeBrightnessChecks();
  else if (scenario == "startup")
    startupChecks(false);
  else if (scenario == "startup-live")
    startupChecks(true);
  else if (scenario == "preview")
    previewChecks();
  else if (scenario == "identify")
    identifyChecks();
  else if (scenario == "races")
    callbackRaceChecks();
  else if (scenario == "name")
    nameChecks();
  else if (scenario == "gatt-change")
    serviceChangeChecks(false);
  else if (scenario == "gatt-ack")
    schemaAckChecks();
  else if (scenario == "gatt-new-bond")
    newBondChecks();
  else if (scenario == "gatt-fallback")
    schemaFallbackChecks();
  else if (scenario == "gatt-mode-failed")
    serviceChangeChecks(true);
  else
    assert(false && "Unknown scenario");
}
