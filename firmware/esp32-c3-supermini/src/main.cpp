#include <Arduino.h>
#include <BLEDevice.h>
#include <BLESecurity.h>
#include <BLEServer.h>
#include <esp_gatts_api.h>
#include <esp_random.h>
#include <freertos/FreeRTOS.h>
#include <freertos/queue.h>
#include <nvs.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstring>
#include <vector>

// Pinned IDF 4.4.7 exports this BTA API but omits it from its public headers.
// Its prebuilt AUTO mode rejects manual indications; runtime MANUAL (1) allows
// bonded Macs to invalidate a GATT cache retained across firmware upgrades.
// Before changing the toolchain, recheck the exported symbol, its signature,
// the MANUAL value and callback behavior, then repeat a bonded upgrade test.
// https://github.com/espressif/esp-idf/blob/v4.4.7/components/bt/host/bluedroid/bta/gatt/bta_gatts_api.c#L597
extern "C" uint8_t BTA_GATTS_SetServiceChangeMode(uint8_t mode);

constexpr char SERVICE_UUID[] = "7d2ea28a-f7bd-485a-bd9d-92ad6ecfe93e";
constexpr char STATUS_UUID[] = "7d2ea28b-f7bd-485a-bd9d-92ad6ecfe93e";
constexpr char BRIGHTNESS_UUID[] = "7d2ea28c-f7bd-485a-bd9d-92ad6ecfe93e";
constexpr char NAME_UUID[] = "7d2ea28d-f7bd-485a-bd9d-92ad6ecfe93e";
constexpr char VERSION_UUID[] = "7d2ea28e-f7bd-485a-bd9d-92ad6ecfe93e";
constexpr char SCHEMA_UUID[] = "7d2ea28f-f7bd-485a-bd9d-92ad6ecfe93e";
// Bump with any GATT layout/semantics change. Only clients that know this
// exact layout may answer the challenge (see src/ble.rs).
constexpr uint8_t GATT_SCHEMA = 1;
#ifndef BROGLOW_FIRMWARE_VERSION
#error "version.py defines BROGLOW_FIRMWARE_VERSION from Cargo.toml"
#endif
constexpr char FIRMWARE_VERSION[] = BROGLOW_FIRMWARE_VERSION;
static_assert(sizeof(FIRMWARE_VERSION) > 1,
              "Firmware version must not be empty");
constexpr size_t MAX_LAMP_NAME_BYTES =
    21;  // 31 - framing (2) - "BroGlow " (8).
constexpr uint32_t PAIRING_MS = 60000;
constexpr uint32_t IDENTIFY_STEP_MS = 100;
constexpr uint32_t STATUS_FADE_MS = 700;
constexpr uint32_t BLE_STATUS_FADE_MS = STATUS_TIMEOUT_MS / 2;
constexpr uint32_t DISCONNECT_FADE_MS = 3000;
constexpr int BUTTON_PIN =
    9;  // BOOT: use only after normal boot, never hold during reset.

constexpr bool safePin(int pin) {
  return pin >= 0 && pin <= 10 && pin != 2 && pin != 8 && pin != 9;
}
static_assert(safePin(LED_RED_PIN) && safePin(LED_YELLOW_PIN) &&
                  safePin(LED_GREEN_PIN),
              "Choose exposed non-strapping GPIOs (defaults: 0, 1, 3)");
static_assert(LED_RED_PIN != LED_YELLOW_PIN && LED_RED_PIN != LED_GREEN_PIN &&
                  LED_YELLOW_PIN != LED_GREEN_PIN,
              "Each LED needs its own GPIO");
static_assert(STATUS_TIMEOUT_MS > 2000,
              "Timeout must exceed the CLI's 2-second heartbeat");
static_assert(BUILTIN_LED_PIN == -1 ||
                  ((safePin(BUILTIN_LED_PIN) || BUILTIN_LED_PIN == 8) &&
                   BUILTIN_LED_PIN != LED_RED_PIN &&
                   BUILTIN_LED_PIN != LED_YELLOW_PIN &&
                   BUILTIN_LED_PIN != LED_GREEN_PIN),
              "Builtin LED needs its own GPIO, or -1 to disable");
static_assert(BUILTIN_LED_BRIGHTNESS >= 0 && BUILTIN_LED_BRIGHTNESS <= 255,
              "Brightness range is 0..255");
static_assert(BUILTIN_LED_ACTIVE_LOW == 0 || BUILTIN_LED_ACTIVE_LOW == 1,
              "Polarity must be 0 or 1");

char line[64];
size_t used = 0;
bool overflow = false;
uint32_t lastStatus = 0;
bool lit = false;
bool hasStatus = false;
bool statusFromBle = false;
bool bleConnected = false;
std::atomic<bool> bleLinkConnected{false};
char appliedStatus = 'N';
uint32_t fadeStarted = 0, fadeDuration = 0;
uint8_t fadeDuties[4] = {}, fadeBrightness = 100, fadeCeiling = 100;
bool resumeWithoutFlash = false;
std::atomic<uint32_t> bleDisconnects{0}, bleDisconnectedAt{0};
uint32_t synchronizedDisconnects = 0;
uint32_t acceptedStatuses = 0;
char identity[13];
char defaultBluetoothName[24];
std::string savedLampName;
bool nameApplyPending = false;
nvs_handle_t nameStorage;
bool nameStorageReady = false;
BLEServer* bleServer;
std::atomic<bool> pairingEnabled{false};
std::atomic<bool> indicationBondsDirty{true};
std::atomic<uint32_t> pairingStarted{0};
std::atomic<bool> authenticated{false};
std::atomic<int> authenticationResult{-1};
std::atomic<uint32_t> bleGeneration{0};
std::atomic<bool> serviceChangeManual{false};
std::atomic<uint32_t> serviceChangeRequests{0};
std::atomic<uint32_t> schemaAcks{0}, serviceChangeSkips{0}, bondEpoch{0};
std::atomic<int> serviceChangeRequestResult{-1}, serviceChangeResult{-1};
uint32_t confirmedGeneration = 0;
bool connectionPulse = false;
uint32_t connectionPulseStarted = 0, statusPatternStarted = 0,
         indicationStarted = 0;
bool startup = true, preview = false, previewIdentify = false;
uint32_t startupStarted = 0, previewStarted = 0, previewGeneration = 0;
uint8_t previewPercent = 0;
enum class Indication {
  Startup,
  Preview,
  Identify,
  Status,
  Fading,
  Pairing,
  Unpaired,
  Waiting,
  Connected,
  Stale
};
Indication indication = Indication::Waiting;
uint8_t duties[4] = {};
uint8_t brightness = 100;
bool buttonReady = false, buttonDown = false, openedOnHold = false,
     resetOnHold = false;
uint32_t buttonPressed = 0;

bool pairingOpen() {
  return pairingEnabled.load() &&
         static_cast<uint32_t>(millis() - pairingStarted.load()) < PAIRING_MS;
}

// Only the idle LEDs may use this cache. Security and diagnostics query the
// stack directly. Refresh periodically in case a bond event preceded storage.
bool unpairedForIndication(uint32_t now) {
  static uint32_t checkedAt = 0;
  static bool unpaired = false;
  if (indicationBondsDirty.load() || now - checkedAt >= 1000) {
    indicationBondsDirty.store(false);
    unpaired = esp_ble_get_bond_device_num() == 0;
    checkedAt = now;
  }
  return unpaired;
}

void openPairing() {
  ++bondEpoch;
  pairingStarted.store(millis());
  pairingEnabled.store(true);
  Serial.print("pairing=open duration_ms=60000\n");
}

void resetBonds() {
  ++bondEpoch;
  indicationBondsDirty.store(true);
  if (bleConnected) bleServer->disconnect(bleServer->getConnId());
  int count = esp_ble_get_bond_device_num();
  if (count < 0) {
    Serial.print("bond_reset=error\n");
    return;
  }
  std::vector<esp_ble_bond_dev_t> bonds(count);
  if (count && esp_ble_get_bond_device_list(&count, bonds.data()) != ESP_OK) {
    Serial.print("bond_reset=error\n");
    return;
  }
  for (int i = 0; i < count; ++i) {
    if (esp_ble_remove_bond_device(bonds[i].bd_addr) != ESP_OK) {
      Serial.print("bond_reset=error\n");
      return;
    }
  }
  Serial.printf("bond_reset=requested count=%d\n", count);
  openPairing();
}

void checkButton() {
  if (digitalRead(BUTTON_PIN) != LOW) {
    buttonReady = true;
    buttonDown = openedOnHold = resetOnHold = false;
    return;
  }
  if (!buttonReady)
    return;  // Require a release after boot before recognizing holds.
  if (!buttonDown) {
    buttonDown = true;
    buttonPressed = millis();
  }
  const uint32_t held = millis() - buttonPressed;
  if (!openedOnHold && held >= 3000) {
    openedOnHold = true;
    openPairing();
  }
  if (!resetOnHold && held >= 10000) {
    resetOnHold = true;
    resetBonds();
  }
}

// The Arduino GAP/GATTS callbacks run serially on Bluedroid's BTC task.
// The main loop only invalidates via bondEpoch and reads atomic diagnostics.
namespace schema {
using Address = std::array<uint8_t, 6>;
struct Peer {
  Address identity{};
  uint8_t type = 0;
  bool operator==(const Peer& other) const {
    return identity == other.identity && type == other.type;
  }
};

// CONNECT can carry a stack pseudo-address after RPA resolution. Accept only
// an unambiguous mapping to a stored peer identity. Never persist key material.
bool resolve(const Address& remote, const uint8_t* authenticatedAddress,
             Peer& peer) {
  int count = esp_ble_get_bond_device_num();
  if (count <= 0 || count > CONFIG_BT_SMP_MAX_BONDS) return false;
  std::vector<esp_ble_bond_dev_t> bonds(count);
  if (esp_ble_get_bond_device_list(&count, bonds.data()) != ESP_OK ||
      count != static_cast<int>(bonds.size()))
    return false;
  bool found = false;
  for (const auto& bond : bonds) {
    const auto& pid = bond.bond_key.pid_key;
    const bool hasId = bond.bond_key.key_mask & ESP_BLE_ID_KEY_MASK;
    const auto matches = [&](const uint8_t* address) {
      return !std::memcmp(bond.bd_addr, address, 6) ||
             (hasId && !std::memcmp(pid.static_addr, address, 6));
    };
    const bool remoteMatch = matches(remote.data());
    const bool authMatch =
        authenticatedAddress && matches(authenticatedAddress);
    if (!remoteMatch && !authMatch) continue;
    if (found || !hasId || !remoteMatch || (authenticatedAddress && !authMatch))
      return false;
    std::copy_n(pid.static_addr, 6, peer.identity.begin());
    peer.type = pid.addr_type;
    const bool randomStatic =
        peer.type == BLE_ADDR_TYPE_RANDOM && (peer.identity[0] & 0xc0) == 0xc0;
    if (peer.identity == Address{} ||
        (peer.type != BLE_ADDR_TYPE_PUBLIC && !randomStatic))
      return false;
    found = true;
  }
  // Two aliases for the same identity in separate records are ambiguous too.
  return found &&
         std::count_if(
             bonds.begin(), bonds.end(), [&](const esp_ble_bond_dev_t& bond) {
               const auto& pid = bond.bond_key.pid_key;
               return (bond.bond_key.key_mask & ESP_BLE_ID_KEY_MASK) &&
                      pid.addr_type == peer.type &&
                      !std::memcmp(pid.static_addr, peer.identity.data(), 6);
             }) == 1;
}

// Each confirmation covers exactly one reconnect. The schema is constant
// for the life of this image. Reboot (including a downgrade) starts empty.
std::vector<Peer> confirmed;
uint32_t epoch = 0;
struct Link {
  Address remote{};
  Peer peer{};
  uint16_t id = 0;
  uint32_t generation = 0, issued = 0;
  bool known = false, verified = false, pending = false;
  bool sawBrightness = false, sawStatus = false, sawName = false;
  std::array<uint8_t, 10> challenge{};
} link;

bool current() {
  return bleLinkConnected.load() && link.generation == bleGeneration.load() &&
         epoch == bondEpoch.load();
}

bool verifiedLink(uint16_t id, const uint8_t* address) {
  return current() && link.verified && id == link.id &&
         (!std::memcmp(link.remote.data(), address, 6) ||
          !std::memcmp(link.peer.identity.data(), address, 6));
}

bool connect(const uint8_t* address, uint16_t id) {
  link = {};
  link.id = id;
  link.generation = bleGeneration.load();
  std::copy_n(address, 6, link.remote.begin());
  const auto nextEpoch = bondEpoch.load();
  if (epoch != nextEpoch) confirmed.clear();
  epoch = nextEpoch;
  link.known = resolve(link.remote, nullptr, link.peer);
  if (!link.known) {
    // An interrupted unknown connection may belong to any previous peer.
    confirmed.clear();
    return false;
  }
  const auto hit = std::find(confirmed.begin(), confirmed.end(), link.peer);
  if (hit == confirmed.end()) return false;
  confirmed.erase(hit);
  return current() && !pairingOpen();
}

void authenticate(const esp_ble_auth_cmpl_t& result) {
  link.pending = link.verified = false;
  Peer actual;
  if (!result.success || !current() ||
      !resolve(link.remote, result.bd_addr, actual) ||
      (link.known && !(link.peer == actual))) {
    confirmed.clear();
    return;
  }
  link.peer = actual;
  link.verified = true;
}

class Callbacks : public BLECharacteristicCallbacks {
  void onRead(BLECharacteristic* target, esp_ble_gatts_cb_param_t* p) override {
    target->setValue(std::string());
    link.pending = false;
    // Arduino replies before validating write payloads. Require the three
    // normal writes to have reached their handlers on this link as well.
    if (!verifiedLink(p->read.conn_id, p->read.bda) || !link.sawBrightness ||
        !link.sawStatus || !link.sawName)
      return;
    link.challenge = {'?', GATT_SCHEMA};
    esp_fill_random(link.challenge.data() + 2, link.challenge.size() - 2);
    link.issued = millis();
    link.pending = true;
    target->setValue(
        std::string(reinterpret_cast<const char*>(link.challenge.data()),
                    link.challenge.size()));
  }
} callbacks;

uint16_t handle = 0;
void write(const esp_ble_gatts_cb_param_t& event) {
  // Inspect the actual write event. Arduino also calls onWrite for prepared
  // commits, which can retain an earlier characteristic value.
  const auto& w = event.write;
  if (!link.pending || !verifiedLink(w.conn_id, w.bda)) return;
  link.pending = false;
  if (w.is_prep || !w.need_rsp || w.offset || w.len != link.challenge.size() ||
      millis() - link.issued >= 3000 || w.value[0] != '!' ||
      std::memcmp(w.value + 1, link.challenge.data() + 1, w.len - 1))
    return;
  if (std::find(confirmed.begin(), confirmed.end(), link.peer) ==
          confirmed.end() &&
      confirmed.size() < CONFIG_BT_SMP_MAX_BONDS) {
    confirmed.push_back(link.peer);
    ++schemaAcks;
  }
}

void gapEvents(esp_gap_ble_cb_event_t event, esp_ble_gap_cb_param_t*) {
  // A new pairing can reuse the same identity. Forget the old bond lifetime.
  if (event == ESP_GAP_BLE_KEY_EVT ||
      event == ESP_GAP_BLE_REMOVE_BOND_DEV_COMPLETE_EVT) {
    indicationBondsDirty.store(true);
    confirmed.clear();
    link.verified = link.pending = false;
  }
}
}  // namespace schema

class SecurityCallbacks : public BLESecurityCallbacks {
  uint32_t onPassKeyRequest() override { return 0; }
  void onPassKeyNotify(uint32_t) override {}
  bool onConfirmPIN(uint32_t) override {
    return false;
  }  // No display/keypad: Just Works.
  bool onSecurityRequest() override { return pairingOpen(); }
  void onAuthenticationComplete(esp_ble_auth_cmpl_t result) override {
    indicationBondsDirty.store(true);
    schema::authenticate(result);
    authenticated.store(result.success);
    authenticationResult.store(result.success ? 0 : 0x100 | result.fail_reason);
  }
} securityCallbacks;

// Latest state wins; callbacks never touch GPIO or the loop's timeout state.
struct BleStatus {
  char state;
  uint32_t received;
  uint32_t generation;
};
struct BleBrightness {
  uint8_t percent;
  uint32_t generation;
  uint32_t received;
  bool identify;
};
struct BleName {
  char label[MAX_LAMP_NAME_BYTES + 1];
  uint32_t generation;
};
QueueHandle_t bleConnections;
QueueHandle_t bleStatuses;
QueueHandle_t bleBrightness;
QueueHandle_t blePreviews;
QueueHandle_t bleNames;

bool validLampName(const std::string& value) {
  if (value.size() > MAX_LAMP_NAME_BYTES) return false;
  for (size_t i = 0; i < value.size();) {
    const auto first = static_cast<uint8_t>(value[i++]);
    size_t extra;
    uint32_t code;
    if (first < 0x80) {
      extra = 0;
      code = first;
    } else if (first >= 0xc2 && first <= 0xdf) {
      extra = 1;
      code = first & 0x1f;
    } else if (first >= 0xe0 && first <= 0xef) {
      extra = 2;
      code = first & 0x0f;
    } else if (first >= 0xf0 && first <= 0xf4) {
      extra = 3;
      code = first & 0x07;
    } else
      return false;
    if (i + extra > value.size()) return false;
    for (size_t j = 0; j < extra; ++j) {
      const auto byte = static_cast<uint8_t>(value[i++]);
      if ((byte & 0xc0) != 0x80) return false;
      code = (code << 6) | (byte & 0x3f);
    }
    if ((extra == 2 && code < 0x800) || (extra == 3 && code < 0x10000) ||
        code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff) || code < 0x20 ||
        (code >= 0x7f && code <= 0x9f))
      return false;
  }
  return true;
}

std::string bluetoothName(const std::string& label) {
  return label.empty() ? defaultBluetoothName : "BroGlow " + label;
}

bool validStatus(char state) {
  return state == 'R' || state == 'Y' || state == 'G' || state == 'N';
}

class ServerCallbacks : public BLEServerCallbacks {
  void onConnect(BLEServer*) override {
    ++bleGeneration;
    authenticated.store(false);
    bleLinkConnected.store(true);
    const bool connected = true;
    xQueueOverwrite(bleConnections, &connected);
  }
  void onDisconnect(BLEServer*) override {
    bleLinkConnected.store(false);
    authenticated.store(false);
    bleDisconnectedAt.store(millis());
    ++bleDisconnects;
    const bool connected = false;
    xQueueOverwrite(bleConnections, &connected);
  }
} serverCallbacks;

void gattEvents(esp_gatts_cb_event_t event, esp_gatt_if_t interface,
                esp_ble_gatts_cb_param_t* parameters) {
  if (event == ESP_GATTS_CONNECT_EVT && serviceChangeManual.load()) {
    serviceChangeResult.store(-1);
    serviceChangeRequestResult.store(-1);
    if (schema::connect(parameters->connect.remote_bda,
                        parameters->connect.conn_id)) {
      ++serviceChangeSkips;
      return;
    }
    ++serviceChangeRequests;
    // ESP_OK means queued; SEND_SERVICE_CHANGE_EVT reports the stack result,
    // not the central's confirmation or successful rediscovery.
    serviceChangeRequestResult.store(
        esp_ble_gatts_send_service_change_indication(
            interface, parameters->connect.remote_bda));
    if (serviceChangeRequestResult.load() != ESP_OK) ++bondEpoch;
  } else if (event == ESP_GATTS_WRITE_EVT && schema::handle &&
             parameters->write.handle == schema::handle) {
    schema::write(*parameters);
  } else if (event == ESP_GATTS_SEND_SERVICE_CHANGE_EVT) {
    serviceChangeResult.store(parameters->service_change.status);
    // No peer or connection ID in this callback. Failure may only revoke.
    if (parameters->service_change.status != ESP_GATT_OK) ++bondEpoch;
  }
}

class StatusCallbacks : public BLECharacteristicCallbacks {
  void onWrite(BLECharacteristic* characteristic) override {
    const std::string value = characteristic->getValue();
    // Arduino's empty prepared-write commit retains the old value. Never replay
    // it.
    characteristic->setValue(std::string());
    if (value.size() != 1 || !validStatus(value[0])) return;
    schema::link.sawStatus = true;
    const BleStatus status{value[0], millis(), bleGeneration.load()};
    xQueueOverwrite(bleStatuses, &status);
  }
} statusCallbacks;

class BrightnessCallbacks : public BLECharacteristicCallbacks {
  void onWrite(BLECharacteristic* characteristic) override {
    const std::string value = characteristic->getValue();
    characteristic->setValue(
        std::string());  // Empty prepared writes must not replay a value.
    if ((value.size() != 1 &&
         (value.size() != 2 || (value[1] != 1 && value[1] != 2))) ||
        static_cast<uint8_t>(value[0]) > 100)
      return;
    if (value.size() == 1) schema::link.sawBrightness = true;
    const BleBrightness setting{static_cast<uint8_t>(value[0]),
                                bleGeneration.load(), millis(),
                                value.size() == 2 && value[1] == 2};
    xQueueOverwrite(value.size() == 1 ? bleBrightness : blePreviews, &setting);
  }
} brightnessCallbacks;

class NameCallbacks : public BLECharacteristicCallbacks {
  void onWrite(BLECharacteristic* characteristic) override {
    const std::string value = characteristic->getValue();
    characteristic->setValue(std::string());
    const bool reset = value == std::string(1, '\0');
    if (!reset && (value.empty() || !validLampName(value))) return;
    schema::link.sawName = true;
    BleName setting{};
    if (!reset) std::memcpy(setting.label, value.data(), value.size());
    setting.generation = bleGeneration.load();
    xQueueOverwrite(bleNames, &setting);
  }
} nameCallbacks;

void applyPendingName() {
  BleName setting;
  if (xQueueReceive(bleNames, &setting, 0) != pdTRUE ||
      setting.generation != bleGeneration.load())
    return;
  // Track what survived the commit even if applying the GAP name fails.
  if (savedLampName != setting.label) {
    if (!nameStorageReady ||
        nvs_set_str(nameStorage, "name", setting.label) != ESP_OK ||
        nvs_commit(nameStorage) != ESP_OK) {
      Serial.print("name=save_failed\n");
      return;
    }
    savedLampName = setting.label;
  } else if (!nameApplyPending) {
    return;
  }
  const std::string name = bluetoothName(savedLampName);
  nameApplyPending = esp_ble_gap_set_device_name(name.c_str()) != ESP_OK;
  if (nameApplyPending) {
    Serial.print("name=apply_failed\n");
    return;
  }
  BLEAdvertising* advertising = BLEDevice::getAdvertising();
  if (!bleLinkConnected.load()) advertising->stop();
  BLEAdvertisementData scanResponse;
  scanResponse.setName(name);
  advertising->setScanResponseData(scanResponse);
  if (!bleLinkConnected.load()) advertising->start();
  Serial.printf("lamp=%s\n", name.c_str());
}

void applyPendingBrightness() {
  BleBrightness setting;
  if (xQueueReceive(bleBrightness, &setting, 0) == pdTRUE &&
      setting.generation == bleGeneration.load()) {
    brightness = setting.percent;
    // A reconnect sends brightness before status. Never relight a stale color.
    const bool watchdogDue =
        hasStatus && statusFromBle &&
        millis() - lastStatus >= STATUS_TIMEOUT_MS - BLE_STATUS_FADE_MS;
    fadeCeiling = fadeDuration || watchdogDue
                      ? std::min(fadeCeiling, brightness)
                      : brightness;
  }
  if (xQueueReceive(blePreviews, &setting, 0) == pdTRUE &&
      setting.generation == bleGeneration.load() && bleLinkConnected.load()) {
    preview = true;
    previewIdentify = setting.identify;
    previewPercent = setting.percent;
    previewStarted = setting.received;
    previewGeneration = setting.generation;
  }
}

void showStatus(char state) {
  lit = state != 'N';
  appliedStatus = state;
}

void applyStatus(char state, uint32_t received, bool fromBle = false) {
  fadeDuration = 0;
  fadeCeiling = brightness;
  statusFromBle = fromBle;
  if (!hasStatus || state != appliedStatus) statusPatternStarted = received;
  showStatus(state);
  hasStatus = true;
  lastStatus = received;
  ++acceptedStatuses;
}

void startStatusFade(uint32_t duration, uint32_t started) {
  fadeDuration = (indication == Indication::Status && lit) ||
                         indication == Indication::Fading
                     ? duration
                     : 0;
  fadeStarted = started;
  fadeBrightness = fadeCeiling = brightness;
  for (size_t channel = 0; channel < 4; ++channel) {
    const unsigned base = channel == 3 ? BUILTIN_LED_BRIGHTNESS : 255;
    const uint8_t configuredDuty = (base * brightness + 50) / 100;
    // A pending brightness reduction may precede the next rendered frame.
    fadeDuties[channel] = std::min(duties[channel], configuredDuty);
  }
}

void outputLeds(uint8_t red, uint8_t yellow, uint8_t green, uint8_t builtin,
                uint8_t percent) {
  uint8_t next[] = {red, yellow, green,
                    BUILTIN_LED_PIN < 0 ? uint8_t(0) : builtin};
  for (size_t channel = 0; channel < 4; ++channel) {
    next[channel] = (static_cast<unsigned>(next[channel]) * percent + 50) / 100;
    if (next[channel] == duties[channel]) continue;
    duties[channel] = next[channel];
    ledcWrite(channel, channel == 3 && BUILTIN_LED_ACTIVE_LOW
                           ? 255 - next[channel]
                           : next[channel]);
  }
}

void renderIndication() {
  const uint32_t now = millis();
  const uint32_t statusAge = now - lastStatus;
  if (hasStatus && statusFromBle && lit && !fadeDuration &&
      statusAge >= STATUS_TIMEOUT_MS - BLE_STATUS_FADE_MS &&
      statusAge < STATUS_TIMEOUT_MS) {
    const uint32_t started =
        lastStatus + STATUS_TIMEOUT_MS - BLE_STATUS_FADE_MS;
    if (indication == Indication::Status) {
      startStatusFade(BLE_STATUS_FADE_MS, started);
    } else if (indication == Indication::Preview ||
               indication == Indication::Identify) {
      // Fade the underlying status on its original clock. The preview's
      // colors and brightness must never become the starting PWM values.
      fadeStarted = started;
      fadeDuration = BLE_STATUS_FADE_MS;
      fadeBrightness = fadeCeiling;
      const uint8_t level = (255 * fadeCeiling + 50) / 100;
      fadeDuties[0] = appliedStatus == 'R' ? level : 0;
      fadeDuties[1] = appliedStatus == 'Y' ? level : 0;
      fadeDuties[2] = appliedStatus == 'G' ? level : 0;
      fadeDuties[3] = 0;
    }
  }
  if (hasStatus && statusAge >= STATUS_TIMEOUT_MS) {
    if (!statusFromBle && indication == Indication::Status && lit)
      startStatusFade(STATUS_FADE_MS, lastStatus + STATUS_TIMEOUT_MS);
    hasStatus = false;
    showStatus('N');
  }
  if (fadeDuration && static_cast<uint32_t>(now - fadeStarted) >= fadeDuration)
    fadeDuration = 0;
  if (connectionPulse &&
      (!hasStatus || !bleLinkConnected.load() || !authenticated.load() ||
       static_cast<uint32_t>(now - connectionPulseStarted) >= 250)) {
    connectionPulse = false;
  }
  if (startup && static_cast<uint32_t>(now - startupStarted) >= 3000)
    startup = false;
  if (preview &&
      (!hasStatus || !bleLinkConnected.load() || !authenticated.load() ||
       previewGeneration != bleGeneration.load() ||
       confirmedGeneration != previewGeneration ||
       static_cast<uint32_t>(now - previewStarted) >=
           (previewIdentify ? 9 * IDENTIFY_STEP_MS : 2000)))
    preview = false;
  const Indication next =
      startup                      ? Indication::Startup
      : preview && previewIdentify ? Indication::Identify
      : preview                    ? Indication::Preview
      : connectionPulse            ? Indication::Connected
      : fadeDuration               ? Indication::Fading
      : hasStatus                  ? Indication::Status
      : bleConnected && (resumeWithoutFlash ||
                         confirmedGeneration == bleGeneration.load())
          ? Indication::Stale
      : pairingOpen()              ? Indication::Pairing
      : unpairedForIndication(now) ? Indication::Unpaired
      : bleConnected               ? Indication::Stale
                                   : Indication::Waiting;
  if (next != indication) {
    indication = next;
    indicationStarted = now;
  }
  uint8_t red = 0, yellow = 0, green = 0, builtin = 0;
  switch (indication) {
    case Indication::Startup: {
      const uint32_t phase = (now - startupStarted) % 1500;
      const uint32_t ramp = phase <= 750 ? phase : 1500 - phase;
      red = yellow = green = ramp * 255 / 750;
      builtin = ramp * BUILTIN_LED_BRIGHTNESS / 750;
      break;
    }
    case Indication::Preview:
    case Indication::Connected:
      red = yellow = green = 255;
      builtin = BUILTIN_LED_BRIGHTNESS;
      break;
    case Indication::Status: {
      red = appliedStatus == 'R' ? 255 : 0;
      yellow = appliedStatus == 'Y' ? 255 : 0;
      green = appliedStatus == 'G' ? 255 : 0;
      const unsigned pulses = appliedStatus == 'R'   ? 3
                              : appliedStatus == 'Y' ? 2
                              : appliedStatus == 'G' ? 1
                                                     : 0;
      const uint32_t phase = (now - statusPatternStarted) % 3000;
      if (phase / 250 < pulses && phase % 250 < 100)
        builtin = BUILTIN_LED_BRIGHTNESS;
      break;
    }
    case Indication::Fading: {
      const uint32_t remaining = fadeDuration - (now - fadeStarted);
      uint8_t levels[4] = {};
      if (fadeBrightness) {
        for (size_t channel = 0; channel < 4; ++channel)
          levels[channel] = std::min<uint32_t>(
              255, remaining * fadeDuties[channel] * fadeCeiling /
                       (fadeDuration * fadeBrightness));
      }
      outputLeds(levels[0], levels[1], levels[2], levels[3], 100);
      return;
    }
    case Indication::Identify:
    case Indication::Pairing: {
      const uint32_t phase =
          now - (indication == Indication::Identify ? previewStarted
                                                    : pairingStarted.load());
      const uint32_t step =
          indication == Indication::Identify ? IDENTIFY_STEP_MS : 250;
      red = phase / step % 3 == 0 ? 255 : 0;
      yellow = phase / step % 3 == 1 ? 255 : 0;
      green = phase / step % 3 == 2 ? 255 : 0;
      if (phase % step < step * 2 / 5) builtin = BUILTIN_LED_BRIGHTNESS;
      break;
    }
    case Indication::Unpaired:
      if ((now - indicationStarted) / 1000 % 2 == 0) {
        red = yellow = green = 255;
        builtin = BUILTIN_LED_BRIGHTNESS;
      }
      break;
    case Indication::Waiting:
    case Indication::Stale:
      break;
  }
  outputLeds(
      red, yellow, green, builtin,
      indication == Indication::Preview || indication == Indication::Identify
          ? previewPercent
          : brightness);
}

const char* indicationName() {
  switch (indication) {
    case Indication::Startup:
      return "startup";
    case Indication::Preview:
      return "preview";
    case Indication::Identify:
      return "identify";
    case Indication::Status:
      return "status";
    case Indication::Fading:
      return "fading";
    case Indication::Pairing:
      return "pairing";
    case Indication::Unpaired:
      return "unpaired";
    case Indication::Waiting:
      return "waiting";
    case Indication::Connected:
      return "connected";
    case Indication::Stale:
      return "stale";
  }
  return "stale";
}

void diagnostic() {
  renderIndication();
  Serial.printf(
      "state=%c red=%d yellow=%d green=%d owner=%s connected=%d "
      "authenticated=%d pairing=%d bonds=%d age_ms=%lu accepted=%lu mode=%s "
      "red_pwm=%u yellow_pwm=%u green_pwm=%u builtin_pwm=%u builtin_pin=%d "
      "brightness=%u gatt_change_manual=%d gatt_change_requests=%lu "
      "gatt_change_request=%d gatt_change_result=%d gatt_schema=%u "
      "gatt_schema_acks=%lu gatt_change_skips=%lu\n",
      appliedStatus, duties[0] > 0, duties[1] > 0, duties[2] > 0,
      bleConnected ? "ble" : "serial", bleConnected,
      bleConnected && authenticated.load(), pairingOpen(),
      esp_ble_get_bond_device_num(),
      static_cast<unsigned long>(millis() - lastStatus),
      static_cast<unsigned long>(acceptedStatuses), indicationName(), duties[0],
      duties[1], duties[2], duties[3], BUILTIN_LED_PIN, brightness,
      serviceChangeManual.load(),
      static_cast<unsigned long>(serviceChangeRequests.load()),
      serviceChangeRequestResult.load(), serviceChangeResult.load(),
      static_cast<unsigned>(GATT_SCHEMA),
      static_cast<unsigned long>(schemaAcks.load()),
      static_cast<unsigned long>(serviceChangeSkips.load()));
}

// The version rides on its own line: INFO parsers match the pair line exactly.
// One literal, so the packaged image provably contains "version=X.Y.Z\n".
void reportVersion() { Serial.print("version=" BROGLOW_FIRMWARE_VERSION "\n"); }

void reportIdentity() {
  Serial.printf("broglow_pair identity=%s service=%s\n", identity,
                SERVICE_UUID);
  reportVersion();
}

void setup() {
  Serial.begin(115200);
  const int pins[] = {LED_RED_PIN, LED_YELLOW_PIN, LED_GREEN_PIN,
                      BUILTIN_LED_PIN};
  for (size_t channel = 0; channel < 4; ++channel) {
    if (pins[channel] < 0) continue;
    digitalWrite(pins[channel],
                 channel == 3 && BUILTIN_LED_ACTIVE_LOW ? HIGH : LOW);
    pinMode(pins[channel], OUTPUT);
    configASSERT(ledcSetup(channel, 2000, 8) != 0);
    // Set idle duty before attaching: active-low onboard LED must start off.
    ledcWrite(channel, channel == 3 && BUILTIN_LED_ACTIVE_LOW ? 255 : 0);
    ledcAttachPin(pins[channel], channel);
  }
  pinMode(BUTTON_PIN, INPUT_PULLUP);
  showStatus('N');
  bleConnections = xQueueCreate(1, sizeof(bool));
  bleStatuses = xQueueCreate(1, sizeof(BleStatus));
  bleBrightness = xQueueCreate(1, sizeof(BleBrightness));
  blePreviews = xQueueCreate(1, sizeof(BleBrightness));
  bleNames = xQueueCreate(1, sizeof(BleName));
  configASSERT(bleConnections && bleStatuses && bleBrightness && blePreviews &&
               bleNames);
  const uint64_t mac = ESP.getEfuseMac();
  char identityBytes[6];
  for (size_t i = 0; i < sizeof(identityBytes); ++i) {
    const auto byte = static_cast<unsigned>((mac >> (8 * i)) & 0xff);
    identityBytes[i] = static_cast<char>(byte);
    snprintf(identity + 2 * i, 3, "%02x", byte);
  }
  snprintf(defaultBluetoothName, sizeof(defaultBluetoothName),
           "BroGlow C3 %02X%02X", static_cast<unsigned>((mac >> 32) & 0xff),
           static_cast<unsigned>((mac >> 40) & 0xff));
  nameStorageReady = nvs_open("broglow", NVS_READWRITE, &nameStorage) == ESP_OK;
  char storedName[MAX_LAMP_NAME_BYTES + 1] = {};
  size_t storedSize = sizeof(storedName);
  savedLampName.clear();
  if (nameStorageReady &&
      nvs_get_str(nameStorage, "name", storedName, &storedSize) == ESP_OK &&
      validLampName(storedName))
    savedLampName = storedName;
  const std::string name = bluetoothName(savedLampName);
  BLEDevice::init(name);
  const uint8_t changeModeResult = BTA_GATTS_SetServiceChangeMode(1);
  serviceChangeManual.store(changeModeResult == 0);
  Serial.printf("gatt_change_manual=%d result=%u\n", serviceChangeManual.load(),
                changeModeResult);
  BLEDevice::setCustomGattsHandler(gattEvents);
  BLEDevice::setCustomGapHandler(schema::gapEvents);
  BLEDevice::setSecurityCallbacks(&securityCallbacks);
  BLESecurity security;
  security.setAuthenticationMode(ESP_LE_AUTH_REQ_SC_BOND);
  security.setCapability(ESP_IO_CAP_NONE);
  security.setKeySize(16);
  security.setInitEncryptionKey(ESP_BLE_ENC_KEY_MASK | ESP_BLE_ID_KEY_MASK);
  security.setRespEncryptionKey(ESP_BLE_ENC_KEY_MASK | ESP_BLE_ID_KEY_MASK);
  uint8_t strict = ESP_BLE_ONLY_ACCEPT_SPECIFIED_AUTH_ENABLE;
  const auto securityResult = esp_ble_gap_set_security_param(
      ESP_BLE_SM_ONLY_ACCEPT_SPECIFIED_SEC_AUTH, &strict, sizeof(strict));
  configASSERT(securityResult == ESP_OK);
  // Do not setEncryptionLevel(): that initiates pairing before our
  // physical-window gate.
  bleServer = BLEDevice::createServer();
  bleServer->setCallbacks(&serverCallbacks);
  BLEService* service = bleServer->createService(SERVICE_UUID);
  BLECharacteristic* status = service->createCharacteristic(
      STATUS_UUID, BLECharacteristic::PROPERTY_WRITE);
  status->setCallbacks(&statusCallbacks);
  status->setAccessPermissions(ESP_GATT_PERM_WRITE_ENCRYPTED);
  BLECharacteristic* brightnessSetting = service->createCharacteristic(
      BRIGHTNESS_UUID, BLECharacteristic::PROPERTY_WRITE);
  brightnessSetting->setCallbacks(&brightnessCallbacks);
  brightnessSetting->setAccessPermissions(ESP_GATT_PERM_WRITE_ENCRYPTED);
  BLECharacteristic* nameSetting = service->createCharacteristic(
      NAME_UUID, BLECharacteristic::PROPERTY_WRITE);
  nameSetting->setCallbacks(&nameCallbacks);
  nameSetting->setAccessPermissions(ESP_GATT_PERM_WRITE_ENCRYPTED);
  // Plain read: the app compares it before offering a USB firmware update.
  BLECharacteristic* version = service->createCharacteristic(
      VERSION_UUID, BLECharacteristic::PROPERTY_READ);
  version->setValue(std::string(FIRMWARE_VERSION));
  BLECharacteristic* confirmation = service->createCharacteristic(
      SCHEMA_UUID,
      BLECharacteristic::PROPERTY_READ | BLECharacteristic::PROPERTY_WRITE);
  confirmation->setAccessPermissions(ESP_GATT_PERM_READ_ENCRYPTED |
                                     ESP_GATT_PERM_WRITE_ENCRYPTED);
  confirmation->setCallbacks(&schema::callbacks);
  service->start();
  schema::handle = confirmation->getHandle();
  BLEAdvertising* advertising = BLEDevice::getAdvertising();
  BLEAdvertisementData advertisement, scanResponse;
  advertisement.setFlags(ESP_BLE_ADV_FLAG_GEN_DISC |
                         ESP_BLE_ADV_FLAG_BREDR_NOT_SPT);
  advertisement.setCompleteServices(BLEUUID(SERVICE_UUID));
  // 3 flag + 18 service + 10 manufacturer bytes fill the legacy 31-byte packet.
  // Company 0xffff is for local prototypes; identify by service UUID AND full
  // MAC.
  advertisement.setManufacturerData(
      std::string(2, '\xff') +
      std::string(identityBytes, sizeof(identityBytes)));
  configASSERT(advertisement.getPayload().size() == 31);
  scanResponse.setName(name);
  advertising->setAdvertisementData(advertisement);
  advertising->setScanResponseData(scanResponse);
  advertising->start();
  if (esp_ble_get_bond_device_num() == 0) openPairing();
  indicationStarted = millis();
  startupStarted = millis();
  Serial.printf("lamp=%s security=sc-bonded button=BOOT\n", name.c_str());
  reportVersion();
}

void synchronizeBleConnection() {
  const uint32_t disconnects = bleDisconnects.load();
  if (disconnects != synchronizedDisconnects) {
    synchronizedDisconnects = disconnects;
    // The one-slot connection queue can coalesce a disconnect and reconnect.
    if (statusFromBle) {
      if (lit || fadeDuration) {
        if (!resumeWithoutFlash) {
          const uint32_t drop = bleDisconnectedAt.load();
          const uint32_t age = drop - lastStatus;
          const uint32_t left =
              age < STATUS_TIMEOUT_MS ? STATUS_TIMEOUT_MS - age : 0;
          startStatusFade(std::min(DISCONNECT_FADE_MS, left), drop);
        }
        hasStatus = false;
        showStatus('N');
      }
      resumeWithoutFlash = true;
    }
  }
  if (xQueueReceive(bleConnections, &bleConnected, 0) == pdTRUE) {
    connectionPulse = false;
    preview = false;
    used = 0;
    overflow = false;
    if (!bleConnected) BLEDevice::startAdvertising();
  }
}

void loop() {
  checkButton();
  if (pairingEnabled.load() && !pairingOpen()) {
    pairingEnabled.store(false);
    Serial.print("pairing=closed\n");
  }
  const int auth = authenticationResult.exchange(-1);
  if (auth >= 0)
    Serial.printf("authentication=%s reason=%d\n", auth ? "failed" : "ok",
                  auth & 0xff);
  synchronizeBleConnection();
  applyPendingName();
  applyPendingBrightness();
  BleStatus status;
  if (xQueueReceive(bleStatuses, &status, 0) == pdTRUE) {
    // Callbacks can arrive between the two queue reads. Synchronize before
    // applying.
    synchronizeBleConnection();
    applyPendingBrightness();  // A brightness write acknowledged before this
                               // status wins.
    const bool connected = bleConnected && bleLinkConnected.load();
    const bool fresh =
        static_cast<uint32_t>(millis() - status.received) < STATUS_TIMEOUT_MS;
    // A queued pre-disconnect color must not cancel the fade or relight the
    // lamp. An acknowledged N can still turn it off.
    if (status.generation == bleGeneration.load() &&
        (connected || status.state == 'N') && (!resumeWithoutFlash || fresh)) {
      // The GATT permission rejects unencrypted writes before the callback
      // runs.
      if (connected) authenticated.store(true);
      const bool skipFlash = resumeWithoutFlash || fadeDuration;
      applyStatus(status.state, status.received, true);
      if (connected && fresh) resumeWithoutFlash = false;
      if (connected && fresh && confirmedGeneration != status.generation) {
        confirmedGeneration = status.generation;
        // Startup already confirms power; do not replay a connection flash
        // for a status received during its two breathing cycles.
        connectionPulse =
            !skipFlash &&
            (!startup ||
             (static_cast<uint32_t>(millis() - startupStarted) >= 3000 &&
              static_cast<uint32_t>(status.received - startupStarted) >= 3000));
        connectionPulseStarted = millis();
      }
    }
  }
  // Bound serial work so continuous malformed USB input cannot starve
  // BLE/expiry.
  const size_t serialBudget =
      std::min(static_cast<size_t>(Serial.available()), sizeof(line));
  for (size_t i = 0; i < serialBudget; ++i) {
    const char ch = static_cast<char>(Serial.read());
    if (ch == '\n') {
      // Accept LF and CRLF, but never fragments of malformed/oversized lines.
      if (used && line[used - 1] == '\r') --used;
      if (!overflow && used == 1 && validStatus(line[0])) {
        if (!bleLinkConnected.load()) applyStatus(line[0], millis());
      } else if (!overflow && used == 1 && line[0] == '?') {
        diagnostic();
      } else if (!overflow && used == 4 && std::memcmp(line, "INFO", 4) == 0) {
        reportIdentity();
      } else if (!overflow && used == 4 && std::memcmp(line, "PAIR", 4) == 0) {
        openPairing();
        reportIdentity();
      }
      used = 0;
      overflow = false;
    } else if (used < sizeof(line)) {
      line[used++] = ch;
    } else {
      overflow = true;
    }
  }
  renderIndication();
  delay(1);
}
