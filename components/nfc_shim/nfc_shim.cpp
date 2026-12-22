/*
 * NFC 検証用シム実装。
 *
 * I2C バスは i2c_new_master_bus (IDF>=5.2、driver/i2c_master.h) で自前で立て、
 * UnitUnified::add(unit, i2c_master_bus_handle_t) に渡す — port+pins 直渡しの
 * add() オーバーロードは Arduino 専用で ESP-IDF native には無い。M5Unified 依存の
 * wiring ヘルパ (m5_unit_unified_wiring.hpp) も使わない (board-aware プリセット
 * 向けで、任意 GPIO を渡すこの用途には不要かつ M5Unified を引き込んでしまう)。
 */
#include "nfc_shim.h"

#include <M5UnitUnified.hpp>
#include <M5UnitUnifiedNFC.h>
#include <M5Utility.hpp>

#include <driver/i2c_master.h>
#include <esp_log.h>

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>

namespace {
constexpr const char* kTag = "nfc_shim";
}  // namespace

namespace {

m5::unit::UnitUnified g_units;
m5::unit::UnitNFC g_unit{};
bool g_ready = false;
// nfc_shim_init が begin() 失敗で抜けたあと、5秒後の再試行 (init_with_retry,
// hub-drivers/src/nfc.rs:68) で bus/add をやり直さずに済ませるための持ち越し
// state (issue #208)。UnitUnified::add() は同じ unit の重複登録を弾くので、
// g_unit_added フラグ無しで「毎回 add」すると再試行が必ず失敗する。unit を
// 外す remove API も無いので、add 済みの bus を i2c_del_master_bus で消す道も無い。
static i2c_master_bus_handle_t g_bus = nullptr;
static bool g_unit_added             = false;
// NFCLayerF/A/B は動作確認済みの診断コード (atom_echo_nfc_test_B) と同じく
// 起動時に1回だけ構築する (2026-07-20, issue #96 切り分け中: 従来は検出試行の
// たびに新規構築していた。デストラクタは=defaultでレジスタは触らないと確認
// 済みだが、まだテストしていない差分としてオブジェクト寿命を揃えてみる)
std::unique_ptr<m5::nfc::NFCLayerF> g_nfc_f;
std::unique_ptr<m5::nfc::NFCLayerA> g_nfc_a;
std::unique_ptr<m5::nfc::NFCLayerB> g_nfc_b;
// Type-A ISO-DEP セッション (issue #110)。open 中は活性化 (ACTIVE) を維持し、
// 複数 APDU を同じセッションで往復させる — DESFire の「選択中アプリ」は
// 活性化セッションに紐づくため、SelectApplication と後続を別セッションに
// 分けると後者が必ず失敗する
bool g_a_session          = false;
uint32_t g_a_session_opened_ms = 0;
// open しっぱなしの上限。これを超えた transceive はセッションを閉じて -7 を返す
constexpr uint32_t kASessionMaxMs = 1500;
// 直近に configureNFCMode() で実際にチップへ反映したモード。呼ぶたびに
// CMD_STOP_ALL_ACTIVITIES + nfc_initial_field_on() (RFフィールドの一旦停止/
// 再始動) が走るため、モードが変わらない限り呼び直さない (2026-07-20,
// issue #96: F/A/B を毎回強制再設定していたのが検出率低下の一因と判明。
// 動作確認済みの診断コードは起動時に1回設定するだけでフィールドを継続させていた)
m5::nfc::NFC g_configured_mode = m5::nfc::NFC::None;

void boost_rf_power();  // 前方宣言 (定義は reset_rf_field の直前)

// フィールドを物理的に落とす (OP レジスタの tx_en/rx_en 直接クリア + 10ms)。
// configureNFCMode をフィールド ON のまま呼ぶと nfc_initial_field_on が
// "Already tx_en" で失敗し、_nfcMode が更新されないまま (→ CHECK_MODE が
// Illegal mode) になるため、モード再設定の前には必ずこれを呼ぶ (2026-07-21 実機)
void rf_field_off_for(uint32_t off_ms)
{
    uint8_t op = 0;
    if (g_unit.readOperationControl(op)) {
        const auto rf_bits =
            static_cast<uint8_t>(m5::unit::st25r3916::regval::tx_en | m5::unit::st25r3916::regval::rx_en);
        g_unit.writeOperationControl(static_cast<uint8_t>(op & static_cast<uint8_t>(~rf_bits)));
        m5::utility::delay(off_ms);
    }
}

void rf_field_off()
{
    rf_field_off_for(10);
}

// 免許証以外の Type-B (-8) と判定した直後に電界を落とす時間 (#155)。
// スマホ (HCE) は WUPB に応答した時点で NFCC の listen 技術が Type-B に固定され、モード切替の
// 10ms の電界断では RF_DEACTIVATE と認識せず、そのタップ中 FeliCa (モバイル Suica) に戻らない
// (実機 2026-09-06: 10ms のままだとスマホ 8 タップ中 4 が無音、無音タップは 5〜6 周連続で F 外れ。
// 100ms 落とすと 11 タップ中 10 発火)。長めに落として Type-B セッションを閉じさせる。
// 免許証経路は通らない (FWI ≥ 12 はここに来ない)
constexpr uint32_t kNotLicenseFieldOffMs = 100;

void ensure_mode(m5::nfc::NFC mode)
{
    if (g_configured_mode == mode) {
        return;
    }
    rf_field_off();  // ON のままだと configureNFCMode の field-on 段が失敗する
    auto cfg = g_unit.config();
    cfg.mode = mode;
    g_unit.config(cfg);
    g_unit.configureNFCMode(mode);
    g_configured_mode = mode;
    // configureNFCMode は 0x2C (レギュレータ電圧) をモード既定値へ書き戻すため
    // 切替のたびにブーストし直し、再設定直後の WUPB/REQ 不感時間もここで払う
    boost_rf_power();
    m5::utility::delay(60);
}

// 失敗セッション後の復旧 (2026-07-21 実機で確認): ATTRIB や APDU が FWT 内
// 無応答で死ぬと、カード側は READY/ACTIVE 状態のまま残り、以後の WUPB を
// 全て無視して延々 rc=-2 になる (カードを一度フィールドから外すまで復帰しない)。
// 復旧はカード側とチップ側の両方が必要 (どちらか片方では直らないことを実機で確認):
//  1. 本物のフィールド断 (OP レジスタの tx_en/rx_en を直接落とし ≥5ms 待つ) で
//     カードを電源リセットして IDLE へ。configureNFCMode() 単体ではフィールドは
//     切れない (nfc_initial_field_on が "Already tx_en" で false を返すだけ)
//  2. フィールド OFF の状態で configureNFCMode(B) を呼び、STOP_ALL_ACTIVITIES +
//     全レジスタ再設定で失敗セッションのチップ状態 (NRT/FIFO 等) をクリアする。
//     フィールドが落ちているので今度は nfc_initial_field_on の正規経路
//     (CMD_NFC_INITIAL_FIELD_ON → tx_en|rx_en) が成功しフィールドも復帰する
// 呼び出し側は再設定後 100ms 以上空けてから WUPB を再開すること (再設定直後
// ~20ms での WUPB は全滅する事象を実機確認。旧実装が偶然動いていたのは
// ポーリング間隔 200ms が空いていたため)
// RF レギュレータ電圧を最大化する (2026-07-21 実験): configure_nfc_b() は
// reg 0x2C に 0xD0 (reg_s=1 手動・中間値) を書くが、Grove 5V 供給なので
// 上限 0xF8 (rege=1111, 目標 5.1V、実際は供給-ドロップアウトでクランプ) まで
// 上げてフィールド振幅=結合マージンを稼ぐ。TX ドライバ抵抗 (d_res) は既に
// 最小=最大出力のため、レジスタで上げられる残りはここだけ
void boost_rf_power()
{
    g_unit.writeRegulatorVoltageControl(0xF8);
}

void reset_rf_field()
{
    rf_field_off();
    // 現在モードを維持したまま再設定 (0x2C が既定値に戻るので直後に boost し直す)
    const auto mode = (g_configured_mode == m5::nfc::NFC::None) ? m5::nfc::NFC::B : g_configured_mode;
    g_unit.configureNFCMode(mode);
    g_configured_mode = mode;
    boost_rf_power();
}

// 開いている Type-A ISO-DEP セッションを閉じる (冪等)。開いていなければ何もしない。
// 各 extern 入口の先頭で呼び、前の呼び出しが閉じ忘れたセッション (Rust 側の
// panic 等) を掃除する — NFC スレッドは 1 本 (hub-drivers/src/nfc.rs) なので、
// 1 周 (数百 ms) 以内に必ずここを通る
void close_a_session()
{
    if (!g_a_session) {
        return;
    }
    g_a_session = false;
    if (g_nfc_a) {
        g_nfc_a->deactivate();  // DESELECT/HLTA
    }
    reset_rf_field();
}

// EF 2F01 (共通データ要素) の READ BINARY レスポンス内オフセット。
// plan/nfc-card-identity.md 記載 (ippoan/AlcoholChecker の NfcReader.kt 実装に準拠):
//   offset 10〜: 交付日 (BCD 4バイト = "YYYYMMDD")
//   offset 18〜: 有効期限 (BCD 4バイト)
// ただし同 doc が例示する READ BINARY の Le=0x11(17) では offset18 まで届かないため
// (17バイトだと index 0-16 まで)、当初は Le=0x20(32) の一発読みにしていたが、
// 実カードは Le=0x20 だと完全無応答 (FWT=1.2s 待ってもフレーム無し) になることを
// 実機で確認 (2026-07-21)。NfcReader.kt 実績の Le=0x11 を第一読みに使い、
// 期限は offset 0x11 からのオフセット指定第二読み (Le=0x0B) で取得する
constexpr uint8_t kApduSelectMf[]    = {0x00, 0xA4, 0x00, 0x00};
constexpr uint8_t kApduSelectEf2F01[] = {0x00, 0xA4, 0x02, 0x0C, 0x02, 0x2F, 0x01};
constexpr uint8_t kApduReadBinary1[]  = {0x00, 0xB0, 0x00, 0x00, 0x11};
// EF 2F01 実レイアウト (2026-07-21 実機 hex ダンプで確定、全17バイト):
//   45 0b | 30 30 38 ("008") | 20 23 06 09 (交付日BCD) | 20 28 05 13 (期限BCD) | 46 02 | ff 04
// つまり TLV(tag45, len 0x0B) の中に version 3バイト + 交付日4バイト + 期限4バイト。
// plan/nfc-card-identity.md の offset 10/18 想定は誤りだった (offset 0x11 の
// READ BINARY は SW 6B00 = EF 長 17 バイト確定)
constexpr int kIssueDateOffset  = 5;
constexpr int kExpiryDateOffset = 9;
constexpr int kBcdFieldLen      = 4;  // 4 bytes BCD -> 8 digits (YYYYMMDD)

void bcd4_to_yyyymmdd(const uint8_t* bcd, char* out /* >= 9 bytes */)
{
    for (int i = 0; i < kBcdFieldLen; ++i) {
        out[i * 2]     = static_cast<char>('0' + ((bcd[i] >> 4) & 0x0F));
        out[i * 2 + 1] = static_cast<char>('0' + (bcd[i] & 0x0F));
    }
    out[8] = '\0';
}

bool sw_ok(const uint8_t* rx, uint16_t rx_len)
{
    // rx の末尾2バイトが SW1SW2。APDU 応答が最低2バイト無ければ失敗扱い。
    return rx_len >= 2 && m5::nfc::apdu::is_response_OK(rx[rx_len - 2], rx[rx_len - 1]);
}

}  // namespace

extern "C" int nfc_shim_scan(int i2c_port, int sda_gpio, int scl_gpio, unsigned char* found, int cap,
                             int* st25_err)
{
    if (g_bus != nullptr) {
        return -1;
    }
    i2c_master_bus_config_t bus_cfg{};
    bus_cfg.i2c_port                     = static_cast<i2c_port_t>(i2c_port);
    bus_cfg.sda_io_num                   = static_cast<gpio_num_t>(sda_gpio);
    bus_cfg.scl_io_num                   = static_cast<gpio_num_t>(scl_gpio);
    bus_cfg.clk_source                   = I2C_CLK_SRC_DEFAULT;
    bus_cfg.glitch_ignore_cnt            = 7;
    bus_cfg.flags.enable_internal_pullup = true;
    i2c_master_bus_handle_t bus = nullptr;
    if (i2c_new_master_bus(&bus_cfg, &bus) != ESP_OK) {
        return -2;
    }
    // 応答の無いアドレスごとに i2c.master が E を吐くので、走査の間だけ黙らせる
    const esp_log_level_t prev = esp_log_level_get("i2c.master");
    esp_log_level_set("i2c.master", ESP_LOG_NONE);
    int n = 0;
    *st25_err = 0;
    for (uint16_t addr = 0x08; addr <= 0x77; ++addr) {
        const esp_err_t err = i2c_master_probe(bus, addr, /*xfer_timeout_ms=*/20);
        if (addr == 0x50) {
            *st25_err = err;
        }
        if (err == ESP_OK && n < cap) {
            found[n] = static_cast<unsigned char>(addr);
        }
        n += err == ESP_OK ? 1 : 0;
    }
    esp_log_level_set("i2c.master", prev);
    i2c_del_master_bus(bus);
    return n;
}

extern "C" int nfc_shim_init(int i2c_port, int sda_gpio, int scl_gpio)
{
    // 起動時から B で begin() する (issue #96: 当面の主用途が免許証読み取りのため。
    // F/A を使うときは ensure_mode() がモード遷移を行う)
    auto cfg  = g_unit.config();
    cfg.mode  = m5::nfc::NFC::B;
    g_unit.config(cfg);

    // UnitUnified::add() は ESP-IDF native では i2c_master_bus_handle_t を取る
    // オーバーロードのみ (port+pins 直渡しは Arduino 専用)。IDF>=5.2 の新 I2C
    // master ドライバでバスを自前で立てて渡す
    i2c_master_bus_config_t bus_cfg{};
    bus_cfg.i2c_port                     = static_cast<i2c_port_t>(i2c_port);
    bus_cfg.sda_io_num                   = static_cast<gpio_num_t>(sda_gpio);
    bus_cfg.scl_io_num                   = static_cast<gpio_num_t>(scl_gpio);
    bus_cfg.clk_source                   = I2C_CLK_SRC_DEFAULT;
    bus_cfg.glitch_ignore_cnt            = 7;
    bus_cfg.flags.enable_internal_pullup = true;

    // bus は在れば再利用 (初回失敗後の再試行で i2c_new_master_bus が「already
    // acquired」で落ちないように)。add も同様に一度成功したら次回はやり直さない
    // (UnitUnified::add() は重複登録を弾く)。begin() だけは毎回無条件で
    // 呼び直せる (issue #208)
    if (g_bus == nullptr) {
        if (i2c_new_master_bus(&bus_cfg, &g_bus) != ESP_OK) {
            return -1;
        }
    }
    if (!g_unit_added) {
        if (!g_units.add(g_unit, g_bus)) {
            return -2;
        }
        g_unit_added = true;
    }
    if (!g_units.begin()) {
        return -3;
    }
    g_configured_mode = m5::nfc::NFC::B;  // begin() が cfg.mode(=B) を反映済み
    boost_rf_power();
    g_nfc_f = std::make_unique<m5::nfc::NFCLayerF>(g_unit);
    g_nfc_a = std::make_unique<m5::nfc::NFCLayerA>(g_unit);
    g_nfc_b = std::make_unique<m5::nfc::NFCLayerB>(g_unit);
    g_ready = true;
    return 0;
}

extern "C" int nfc_shim_poll_felica_idm(char* out_hex, int out_cap)
{
    if (!g_ready || out_cap < 17) {
        return -1;
    }
    close_a_session();  // 前周の open が残っていたら掃除する (#110)
    // UnitUnified::update() を呼ばずに detect() だけ叩くと常に未検出になる実機
    // 事象を確認 (2026-07-20)。M5 公式サンプル (examples/UnitUnified/NFCF/Detect)
    // も loop() 毎回 Units.update() を呼んでおり、内部状態機械の駆動に必須
    g_units.update();
    ensure_mode(m5::nfc::NFC::F);
    m5::nfc::f::PICC picc{};
    // 存在検知ゲート方式では「かざされている」ことが分かってから呼ばれるため、
    // 短い予算で足りる (検出自体は数ms。存在が続く限り外側ループが再試行する)
    if (!g_nfc_f->detect(picc, /*timeout_ms=*/60U)) {
        return 0;  // 未検出 (エラーではない)
    }
    const std::string idm = picc.idmAsString();
    const int len          = static_cast<int>(idm.size());
    if (len <= 0 || len >= out_cap) {
        return -2;
    }
    std::memcpy(out_hex, idm.c_str(), static_cast<size_t>(len) + 1);
    return len;
}

// NFC-A (Type-A, NTAG21x/MIFARE 等) の UID 検出。既知良品の NTAG213 で
// F/B 検出が無反応な事象の切り分け用に追加 (2026-07-20)
extern "C" int nfc_shim_poll_nfca_uid(char* out_hex, int out_cap)
{
    if (!g_ready || out_cap < 21) {
        return -1;
    }
    close_a_session();  // 前周の open が残っていたら掃除する (#110)
    g_units.update();
    ensure_mode(m5::nfc::NFC::A);
    m5::nfc::a::PICC picc{};
    // 理由は nfc_shim_poll_felica_idm のコメント参照
    if (!g_nfc_a->detect(picc, /*timeout_ms=*/60U)) {
        return 0;  // 未検出 (エラーではない)
    }
    const std::string uid = picc.uidAsString();
    const int len          = static_cast<int>(uid.size());
    if (len <= 0 || len >= out_cap) {
        return -2;
    }
    std::memcpy(out_hex, uid.c_str(), static_cast<size_t>(len) + 1);
    return len;
}

namespace {

// 1 セッション試行: select (WUPB→ATTRIB) → SELECT MF → SELECT EF 2F01 → READ BINARY。
// issue #96 で確定した要点:
//  - detect() は使わない (検出直後の HLTB でカードが HALT に落ち、免許証は WUPB
//    起床に応答しない)。select() の WUPB は IDLE も起こすので存在検出を兼ねる
//  - ATTRIB 応答には ATQB の FWI (実測 FWI=12 → FWT≈1.24s) が適用されるため
//    select() の既定 TIMEOUT_ATTRIB=50ms では取りこぼす → 1300ms
//  - ATTRIB 後の APDU は ISO-DEP (I-block) フレーミング必須。NFCBFileSystem の
//    構築副作用で activatedPICC の FWI/FSC から isoDEP config を設定し、
//    AlcoholChecker (NfcReader.kt) 実績のバイト列を transceiveAPDU で送る
// 免許証として読みにいく FWI の下限 (ATQB の Protocol Info)。実測 (2026-12-02 時点):
//   - 免許証 (北海道で測ったもの) = proto B3 81 C1 → FWI 12
//   - 免許証 (北九州の Vein Station で読んだもの) = proto 91 81 B1 → FWI 11
//   - スマホの HCE = proto 80 81 71 → FWI 7
// **12 にしない** — 下限 12 のとき、北九州の免許証 (FWI 11) が -8 に落ち一切読めなかった (#378)。
// 免許証の IC は交付元・世代で違うので、弾くのはスマホ (7) 以下だけにする
constexpr uint8_t kLicenseFwiMin = 8;

// 実測済みの免許証の FWI。これ以外の Type-B は ATQB をログに残し、下限を見直す材料にする
bool is_known_license_fwi(uint8_t fwi)
{
    return fwi == 11 || fwi == 12;
}

// 最後にログに出した ATQB の protocol 3 バイト。カードを置いている間は 0.1 秒ごとに WUPB が
// 通るので、同じカードを置いたままだと毎周同じ行が出て記録のリングを押し流す (3 秒で 37 行、
// 2026-12-02)。**カードが離れた (WUPB 無応答) ら忘れる** — 次にかざしたときはまた出す
uint8_t g_last_logged_proto[3] = {};
bool g_atqb_logged             = false;

void log_unknown_atqb_once(const uint8_t* proto, uint8_t fwi)
{
    if (is_known_license_fwi(fwi)) {
        return;
    }
    if (g_atqb_logged && std::memcmp(g_last_logged_proto, proto, sizeof(g_last_logged_proto)) == 0) {
        return;
    }
    std::memcpy(g_last_logged_proto, proto, sizeof(g_last_logged_proto));
    g_atqb_logged = true;
    ESP_LOGW("nfc_shim", "ATQB proto=%02X %02X %02X FWI=%u (%s)", proto[0], proto[1], proto[2],
             static_cast<unsigned>(fwi), fwi < kLicenseFwiMin ? "reject" : "try license");
}

int try_read_license_once(char* out_issue, char* out_expiry)
{
    m5::nfc::b::PICC picc{};
    const auto t0 = m5::utility::millis();
    // ATQB ゲート (#155): ATTRIB の前に WUPB で ATQB だけ取り、FWI が免許証プロファイル未満なら
    // 免許証でない Type-B (スマホの HCE 等) として -8 を即返す。理由は 2 つ:
    //  1. HCE を ISO-DEP で活性化 (ATTRIB → SELECT MF → DESELECT) すると、スマホはその後
    //     数秒 FeliCa (モバイル Suica) に応答しなくなる (実機 2026-09-06: 約 10 タップ中 5 が無音)
    //  2. ATTRIB 50ms + SELECT MF + deactivate + reset_rf_field + 60ms の約 230ms を省ける
    // 免許証は ATQB proto=B3 81 C1 (FWI=12)、スマホは 80 81 71 (FWI=7)。判定は FWI だけ
    // (ISO14443-4 bit は両方 1、protocol[0] は bit rate capability で IC ごとに変わりうる)。
    // FWI の抽出式は NFCLayerB::select() のログと同じ。直後の select() がもう一度 WUPB を
    // 打つ (二重 WUPB、数 ms) のは許容する
    {
        m5::nfc::b::PICC probe{};
        uint16_t len = m5::nfc::b::ATQB_LENGTH;
        if (!g_nfc_b->wakeup(probe.atqb, len)) {
            g_atqb_logged = false;  // カードが離れた。次にかざしたらまたログに出す
            return -2;  // WUPB 無応答 = カード無し (select() の WUPB 失敗と同じ扱い)
        }
        const uint8_t fwi = (probe.protocol[2] >> 4) & 0x0F;
        log_unknown_atqb_once(probe.protocol, fwi);
        if (fwi < kLicenseFwiMin) {
            rf_field_off_for(kNotLicenseFieldOffMs);  // 直後の F でスマホが FeliCa に応答するように
            return -8;  // 免許証以外の Type-B (ATQB の FWI)
        }
    }
    // ATTRIB 待ちは 100ms (2026-07-21 短縮): 応答するカードは数十 ms で返す一方、
    // 応答しないケースは FWT (FWI=12 → 1.24s) まで待っても来ないことを実測済み。
    // 早く見切って即リセット→再試行した方がトータルの検出が速い
    if (!g_nfc_b->select(picc, /*timeout_ms=*/50U)) {
        // 失敗の種別を所要時間で判別する (2026-07-21、静止カードが無反応になる
        // 問題の対策): WUPB 無応答なら req timeout 5ms 前後で即戻るが、ATQB を
        // 受信して ATTRIB 応答待ち (FWT≈1.3s) で死んだ場合は長くかかる。後者の
        // カードは READY 状態でスタックし以後 WUPB を無視するため (ISO 14443-3:
        // READY は REQB/WUPB に応答しない)、-3 を返して呼び出し元に即リセット
        // させる。カードを動かすと反応するのはフィールド出入りの再起動で
        // IDLE に戻るため — 静止時は明示リセットが必須
        return (m5::utility::millis() - t0 >= 30U) ? -3 : -2;
    }

    m5::nfc::NFCBFileSystem fs_cfg(*g_nfc_b);
    (void)fs_cfg;
    auto* dep = g_nfc_b->isoDEP();
    // APDU の FWT も 100ms に短縮 (理由は select と同じ)。カードが S(WTX) で
    // 延長要求してきた場合は wtx_max まで自動で待つので安全
    const m5::nfc::isodep::policy_t fast_policy{/*fwt_ms=*/50U, /*wtx_max_ms=*/2000U, /*max_retries=*/0};

    uint8_t rx[64];
    uint16_t rx_len;

    rx_len = sizeof(rx);
    if (!dep->transceiveAPDU(rx, rx_len, kApduSelectMf, sizeof(kApduSelectMf), &fast_policy) || !sw_ok(rx, rx_len)) {
        g_nfc_b->deactivate();
        return -4;  // SELECT MF 失敗 (免許証以外の Type-B カードの可能性)
    }

    rx_len = sizeof(rx);
    if (!dep->transceiveAPDU(rx, rx_len, kApduSelectEf2F01, sizeof(kApduSelectEf2F01), &fast_policy) || !sw_ok(rx, rx_len)) {
        g_nfc_b->deactivate();
        return -5;  // SELECT EF 2F01 失敗
    }

    // EF は全17バイトなので Le=0x11 の一発読みで交付日・期限とも取れる
    // (Le=0x20 だと実カードが不安定になる事象を実機で確認済み)
    rx_len = sizeof(rx);
    if (!dep->transceiveAPDU(rx, rx_len, kApduReadBinary1, sizeof(kApduReadBinary1), &fast_policy) || !sw_ok(rx, rx_len)) {
        g_nfc_b->deactivate();
        return -6;  // READ BINARY 失敗
    }
    g_nfc_b->deactivate();

    const int data_len = static_cast<int>(rx_len) - 2;
    if (data_len < kExpiryDateOffset + kBcdFieldLen) {
        return -7;  // 想定より短い (EF 実長 17 バイトの想定と不一致)
    }

    bcd4_to_yyyymmdd(rx + kIssueDateOffset, out_issue);
    bcd4_to_yyyymmdd(rx + kExpiryDateOffset, out_expiry);
    return 0;
}

// 1 セッション試行 (Type-A ISO-DEP 汎用 APDU、issue #105)。
// WUPA (IDLE/HALT→READY) → select() (anti-collision→ACTIVE。picc が
// ISO14443-4 対応なら select() 内部で RATS まで実施し isoDEP() の
// FSC/FWT を ATS から自動設定する、nfc_layer_a.cpp 参照) → transceiveAPDU
// → deactivate (HLTA)。免許証 (Type-B) の try_read_license_once と違い
// APDU の中身 (どの AID を SELECT するか等) はここに持たず呼び出し元
// (Rust) から受け取る — 車検証以外の AID/APDU にも使い回せる汎用プリミティブ
// RATS 応答 (ATS) を生バイト列に戻して out へ写す。ATS 構造体 (M5Unit-NFC の
// nfc/a/nfca.hpp) は TL/T0 と条件付きの TA/TB/TC、historical を別々に持つので、
// T0 の存在ビットを見てワイヤ上の並びを組み直す。戻り値は写したバイト数
int copy_ats(const m5::nfc::a::ATS& ats, uint8_t* out, int cap)
{
    if (out == nullptr || cap <= 0) {
        return 0;
    }
    uint8_t buf[5 + 32];
    int n    = 0;
    buf[n++] = ats.TL;
    buf[n++] = ats.T0;
    if (ats.validTA()) {
        buf[n++] = ats.TA;
    }
    if (ats.validTB()) {
        buf[n++] = ats.TB;
    }
    if (ats.validTC()) {
        buf[n++] = ats.TC;
    }
    const int hist = std::min<int>(static_cast<int>(ats.historical_len), static_cast<int>(ats.historical.size()));
    for (int i = 0; i < hist; ++i) {
        buf[n++] = ats.historical[static_cast<size_t>(i)];
    }
    const int copied = std::min(n, cap);
    std::memcpy(out, buf, static_cast<size_t>(copied));
    return copied;
}

// 1 セッション活性化試行 (issue #110)。try_transceive_apdu_a_once の
// 活性化部分 (WUPA → select (RATS 込み) → ISO14443-4 判定) と同一で、
// deactivate せずに ACTIVE のまま抜けるところだけが違う
int try_open_a_session_once(uint8_t* out_ats, int ats_cap)
{
    uint16_t atqa = 0;
    if (!g_nfc_a->wakeup(atqa)) {
        return -2;  // カード無し
    }
    m5::nfc::a::PICC picc{};
    if (!g_nfc_a->select(picc)) {
        return -3;  // anti-collision/SELECT (RATS 含む) 失敗
    }
    if (!picc.isISO14443_4()) {
        g_nfc_a->deactivate();
        return -4;  // ISO14443-4 非対応 (単純メモリタグ等)
    }
    g_a_session           = true;
    g_a_session_opened_ms = m5::utility::millis();
    return copy_ats(picc.ats, out_ats, ats_cap);
}

int try_transceive_apdu_a_once(const uint8_t* cmd, uint16_t cmd_len, uint8_t* rx, uint16_t& rx_len)
{
    uint16_t atqa = 0;
    // タイムアウト/リセット方針は try_read_license_once (Type-B) と同型:
    // 応答が無いカード無し (-2) は即戻り、READY 相当でスタックしうる途中死
    // (-3/-4) は呼び出し元でリセット判断させる
    if (!g_nfc_a->wakeup(atqa)) {
        return -2;  // カード無し
    }
    m5::nfc::a::PICC picc{};
    if (!g_nfc_a->select(picc)) {
        return -3;  // anti-collision/SELECT (RATS 含む) 失敗
    }
    if (!picc.isISO14443_4()) {
        g_nfc_a->deactivate();
        return -4;  // ISO14443-4 非対応 (単純メモリタグ等、車検証ではあり得ない)
    }

    auto* dep = g_nfc_a->isoDEP();
    const m5::nfc::isodep::policy_t fast_policy{/*fwt_ms=*/50U, /*wtx_max_ms=*/2000U, /*max_retries=*/0};
    const bool ok = dep->transceiveAPDU(rx, rx_len, cmd, cmd_len, &fast_policy);
    g_nfc_a->deactivate();
    return ok ? 0 : -5;  // APDU 送受信失敗
}

}  // namespace

// アンテナ振幅の実測 (0-255、失敗時 -1)。カード接近によるアンテナ離調で値が
// 変わるなら「プロトコル非依存の存在検知」に使える (ST25R3916 wake-up mode /
// AN5320 と同じ測定系)。issue #96 初期に「カード有無で不変」の記録があるが、
// それはブリングアップが壊れていた時期の観測のため、正常構成で再検証する
// (2026-07-21)。存在検知が成立すれば、待機は測定のみ・提示時だけ F→A→B を
// 逐次ポーリングする方式にでき、モード切替コストを提示時に限定できる
namespace {
int measure_ad(uint8_t cmd)
{
    if (!g_ready) {
        return -1;
    }
    if (!g_unit.writeDirectCommand(cmd)) {
        return -1;
    }
    m5::utility::delay(1);  // 測定完了 (I_dct) は数十µs、余裕を持って 1ms
    uint8_t v = 0;
    if (!g_unit.readADConverterOutput(v)) {
        return -1;
    }
    return static_cast<int>(v);
}
}  // namespace

// B モードへ戻す (電界 ON のまま)。既に B なら何もしない (ensure_mode の early return)。
// Rust 側の PollOrder::LicenseFirst が周末に呼び、待機と次周先頭の B を切替ゼロにする
// (#155 step 4)。それ以外の用途には使わない
extern "C" void nfc_shim_prepare_mode_b(void)
{
    if (!g_ready) {
        return;
    }
    close_a_session();  // 前周の open が残っていたら掃除する (#110)
    ensure_mode(m5::nfc::NFC::B);
}

extern "C" int nfc_shim_measure_amplitude(void)
{
    return measure_ad(m5::unit::st25r3916::command::CMD_MEASURE_AMPLITUDE);
}

// 位相測定 (RFO-RFI 間の位相差、0-255)。スマホ (モバイルSuica 等) は NFC
// アンテナが小さくフェライトシールド付きで振幅にはほぼ出ないため、位相も
// 併用して存在検知する (AN5320 の wake-up mode が振幅/位相/静電容量の3系統を
// 持つのはこのため。2026-07-21)
extern "C" int nfc_shim_measure_phase(void)
{
    return measure_ad(m5::unit::st25r3916::command::CMD_MEASURE_PHASE);
}

extern "C" int nfc_shim_read_license_expiry(char* out_issue, int issue_cap, char* out_expiry, int expiry_cap)
{
    if (!g_ready || issue_cap < 9 || expiry_cap < 9) {
        return -1;
    }
    close_a_session();  // 前周の open が残っていたら掃除する (#110)
    g_units.update();  // 理由は nfc_shim_poll_felica_idm のコメント参照
    ensure_mode(m5::nfc::NFC::B);

    // 安定化リトライ (2026-07-21 実機計測): 1回の呼び出し内で予算いっぱいまで
    // セッション全体を再試行する。リセットの方針が肝:
    //  - WUPB 無応答 (-2) ではリセットしない。フィールドを連続維持した方が
    //    カードの電源が安定し検出が速い (診断コードはリセット無しで安定検出。
    //    逆に -2 のたびにフィールド断を入れる方式は、設置中のカードの起動を
    //    繰り返し中断してしまい、数秒〜十数秒の全滅区間を作ることを実機確認)
    //  - セッション途中死 (-4/-5/-6) の直後だけリセットする (カードが
    //    READY/ACTIVE で固まり、チップ状態も汚れるため。リセット無しの
    //    再試行は無意味なことを実機確認)
    //  - 免許証以外の Type-B (-8、ATQB の FWI で判定) は途中死ではないのでリセットしない。
    //    ISO-DEP を活性化していないのでカード側にも汚れは無い
    //  - 全滅のまま予算を使い切ったら最後に1回だけリセット (ATTRIB 失敗で
    //    READY スタックしたカードの保険。次の呼び出しまで ≥200ms 空くので
    //    再設定直後 WUPB 全滅問題は踏まない)
    // 存在検知ゲート方式では B が空でもすぐ F/A に順番を回したいので短め
    // (存在が続く限り外側ループが B→F→A 掃引を繰り返す)
    constexpr uint32_t kBudgetMs = 150;
    const auto budget_end = m5::utility::millis() + kBudgetMs;
    int last_rc = -2;

    while (m5::utility::millis() <= budget_end) {
        const int rc = try_read_license_once(out_issue, out_expiry);
        if (rc == 0) {
            // 成功後もリセットしてカードを即 IDLE に戻す (2026-07-21): 読み取り後の
            // カードは deactivate に失敗して ACTIVE のまま沈黙するため、リセット
            // しないと次の検出まで丸2呼び出し (≒2秒) の死角ができる。リセット
            // すれば置きっぱなしのカードは毎サイクル再読取りでき (緑が維持される)、
            // 連続タップにも即応する
            reset_rf_field();
            return 0;
        }
        if (rc == -8) {
            return rc;  // 免許証以外の Type-B。予算を使い切らず即戻り、呼び出し側が F/A へ回す
        }
        if (rc != -2) {
            last_rc = rc;  // 途中死の理由は最後のものを返す
            reset_rf_field();
            m5::utility::delay(60);  // 再設定直後の WUPB 不感時間の実験値 (100ms は安全確認済み、60ms を試行中)
        }
    }
    if (last_rc == -2) {
        // READY スタック解除の保険リセットは間引く (2026-07-21 実機で確認):
        // 毎呼び出し末尾に入れると、再設定後の不感時間 (数百 ms) が 0.5s
        // サイクルの大半を食い潰し、カードを置いていても十数秒 ATQB ゼロの
        // 無反応区間ができる。約3.5秒に1回で保険としては十分
        static uint32_t s_idle_calls = 0;
        if (++s_idle_calls >= 6) {
            s_idle_calls = 0;
            reset_rf_field();
        }
    }
    return last_rc;
}

// Type-A ISO-DEP 汎用 APDU transceive (issue #105)。AID や解釈は呼び出し元
// (Rust) が cmd/out で自由に指定できる — プロトコル固有のバイト列を C++ 側に
// ハードコードしない設計 (Plan agent レビュー結果を反映、2026-07-21)。
// WUPA→SELECT(RATS込み)→APDU→HLTA を実機で調整済みのリトライ/リセット方針
// (免許証セッションと同型) で行う。
extern "C" int nfc_shim_transceive_apdu_a(const uint8_t* cmd, int cmd_len, uint8_t* out, int out_cap)
{
    if (!g_ready || cmd == nullptr || cmd_len <= 0 || out == nullptr || out_cap < 2) {
        return -1;
    }
    close_a_session();  // 前周の open が残っていたら掃除する (#110)
    g_units.update();  // 理由は nfc_shim_poll_felica_idm のコメント参照
    ensure_mode(m5::nfc::NFC::A);

    constexpr uint32_t kBudgetMs = 100;
    const auto budget_end = m5::utility::millis() + kBudgetMs;
    int last_rc = -2;

    while (m5::utility::millis() <= budget_end) {
        uint16_t rx_len = static_cast<uint16_t>(out_cap);
        const int rc = try_transceive_apdu_a_once(cmd, static_cast<uint16_t>(cmd_len), out, rx_len);
        if (rc == 0) {
            reset_rf_field();  // 理由は nfc_shim_read_license_expiry と同じ
            return static_cast<int>(rx_len);
        }
        if (rc != -2) {
            last_rc = rc;
            reset_rf_field();
            m5::utility::delay(60);
        }
    }
    return last_rc;
}

// ===== Type-A ISO-DEP セッション API (issue #110) =====
// 電子車検証 (DESFire) は SelectApplication で選んだアプリが**活性化セッションに
// 紐づく**ため、1 セッション 1 APDU の nfc_shim_transceive_apdu_a では
// SelectApplication → GetFileIDs が成立しない。セッションを跨いで使う口を分けて用意する。
// プロトコル固有のバイト列は一切ここに置かない (呼び出し元 = Rust が組む)

extern "C" int nfc_shim_isodep_a_open(uint8_t* out_ats, int ats_cap)
{
    if (!g_ready || (out_ats != nullptr && ats_cap <= 0)) {
        return -1;
    }
    close_a_session();  // 二重 open を作らない (前の open は必ず閉じてから開く)
    g_units.update();   // 理由は nfc_shim_poll_felica_idm のコメント参照
    ensure_mode(m5::nfc::NFC::A);

    // リトライ方針は nfc_shim_transceive_apdu_a と同じ (予算 100ms、カード無し
    // (-2) ではリセットせずフィールドを維持、途中死はリセット + 60ms 後に再試行)
    constexpr uint32_t kBudgetMs = 100;
    const auto budget_end        = m5::utility::millis() + kBudgetMs;
    int last_rc                  = -2;

    while (m5::utility::millis() <= budget_end) {
        const int rc = try_open_a_session_once(out_ats, ats_cap);
        if (rc >= 0) {
            return rc;  // 写した ATS のバイト数
        }
        if (rc != -2) {
            last_rc = rc;
            reset_rf_field();
            m5::utility::delay(60);
        }
    }
    return last_rc;
}

extern "C" int nfc_shim_isodep_a_transceive(const uint8_t* cmd, int cmd_len, uint8_t* out, int out_cap)
{
    if (!g_ready || cmd == nullptr || cmd_len <= 0 || out == nullptr || out_cap < 2) {
        return -1;
    }
    if (!g_a_session) {
        return -7;  // セッション無し
    }
    // 開きっぱなしの保険。カードを外されたまま往復を続けると 1 周が伸び、
    // TapGate の確定窓と watchdog に効いてくる
    if (m5::utility::millis() - g_a_session_opened_ms > kASessionMaxMs) {
        close_a_session();
        return -7;
    }

    auto* dep = g_nfc_a->isoDEP();
    // WTX の方針は try_transceive_apdu_a_once と同じ。FWT は試験版 (ippoan/alc-app#1250) だけ
    // 300ms — 50ms だと FWI 8 (約 77ms) の携帯は正常に動いていても -5 になりうる
    const m5::nfc::isodep::policy_t fast_policy{/*fwt_ms=*/300U, /*wtx_max_ms=*/2000U, /*max_retries=*/0};
    uint16_t rx_len = static_cast<uint16_t>(std::min(out_cap, 0xFFFF));
    if (!dep->transceiveAPDU(out, rx_len, cmd, static_cast<uint16_t>(cmd_len), &fast_policy)) {
        close_a_session();  // 途中死したカードは ACTIVE で固まるので必ず落とす
        return -5;
    }
    return static_cast<int>(rx_len);
}

// ===== 携帯との APDU の中継 (試験版だけが呼ぶ、ippoan/alc-app#1250) =====
// nfc_shim_isodep_a_transceive を使わない理由は 2 つ:
//  1. transceiveAPDU は 61xx / 6Cxx を自分で追って応答をまとめる。中継は SW をそのまま PC へ返す
//  2. 携帯はアプリの返事を待つ間 S(WTX) を送り続け、transceiveINF はそれが続く限り戻らない。
//     呼び出し元の持ち時間で必ず打ち切る
namespace {

// 持ち時間が尽きたら送受信を失敗にする層。実際の送受信は start で渡した層に任せる
class RelayLayer final : public m5::nfc::NFCLayerInterface {
public:
    void start(m5::nfc::NFCLayerInterface& base, const uint32_t budget_ms)
    {
        _base    = &base;
        _until   = static_cast<uint32_t>(m5::utility::millis()) + budget_ms;
        _expired = false;
    }
    bool expired() const
    {
        return _expired;
    }
    bool transceive(uint8_t* rx, uint16_t& rx_len, const uint8_t* tx, const uint16_t tx_len,
                    const uint32_t timeout_ms) override
    {
        const int32_t left = remaining();
        if (left > 0 && _base->transceive(rx, rx_len, tx, tx_len, std::min(timeout_ms, static_cast<uint32_t>(left)))) {
            return true;
        }
        _expired = remaining() <= 0;
        rx_len   = 0;  // 失敗時に IsoDEP が受信バイトをログへ出さないように
        return false;
    }
    uint16_t maximum_fifo_depth() const override
    {
        return _base->maximum_fifo_depth();
    }
    // 以下は IsoDEP が使わない (純粋仮想なので置くだけ)
    bool read(uint8_t*, uint16_t&, const uint16_t) override
    {
        return false;
    }
    bool write(const uint16_t, const uint8_t*, const uint16_t) override
    {
        return false;
    }
    uint16_t first_user_block() const override
    {
        return 0;
    }
    uint16_t last_user_block() const override
    {
        return 0;
    }
    uint16_t user_area_size() const override
    {
        return 0;
    }
    uint16_t unit_size_read() const override
    {
        return 0;
    }
    uint16_t unit_size_write() const override
    {
        return 0;
    }

private:
    int32_t remaining() const
    {
        return static_cast<int32_t>(_until - static_cast<uint32_t>(m5::utility::millis()));
    }
    m5::nfc::NFCLayerInterface* _base{};
    uint32_t _until{};
    bool _expired{};
};

RelayLayer g_relay_layer;
m5::nfc::isodep::IsoDEP g_relay_dep{g_relay_layer};

}  // namespace

// nfc_shim_isodep_a_open の直後に 1 回呼ぶ。ATS で決まった設定を写し、block number を 0 に戻す
extern "C" int nfc_shim_relay_begin(void)
{
    if (!g_ready || !g_a_session) {
        return -7;
    }
    g_relay_dep.config(g_nfc_a->isoDEP()->config());
    return 0;
}

// APDU をそのまま 1 往復する。budget_ms で必ず戻る。閉じるのは呼び出し元。
// 戻り値: >=0 受信バイト数 (SW 込み), -1 引数不正, -5 送受信失敗, -7 セッション無し, -8 持ち時間切れ
extern "C" int nfc_shim_relay_transceive(const uint8_t* cmd, int cmd_len, uint8_t* out, int out_cap, uint32_t budget_ms)
{
    if (!g_ready || cmd == nullptr || cmd_len <= 0 || out == nullptr || out_cap < 256) {
        return -1;
    }
    if (!g_a_session) {
        return -7;
    }
    const m5::nfc::isodep::policy_t policy{/*fwt_ms=*/300U, /*wtx_max_ms=*/5000U, /*max_retries=*/0};
    uint16_t rx_len = static_cast<uint16_t>(std::min(out_cap, 0xFFFF));
    g_relay_layer.start(*g_nfc_a, budget_ms);
    if (!g_relay_dep.transceiveINF(out, rx_len, cmd, static_cast<uint16_t>(cmd_len), nullptr, &policy)) {
        return g_relay_layer.expired() ? -8 : -5;
    }
    return static_cast<int>(rx_len);
}

// ===== マイナ免許証の試験 (試験版だけが呼ぶ、ippoan/alc-app#1250) =====
// 警察庁の公開仕様「免許情報記録個人番号カードの仕様」(V010 別紙3・別添3-1)。
//  - 番号が無いとき: 暗証番号なしで読める WEF01 (暗証番号の設定の有無) と、照合の残り回数を読む
//  - 番号が在るとき: **10 回残っているときだけ照合を 1 回**送り、WEF02 から有効期間の末日 (C5)、
//    免許情報記録番号 (E7)、免許の年月日 (E9 二・小・原 / EA 他 / EB 二種) だけを取り出す
// **送る命令はここに固定する。** 呼び出し元から APDU を受け取らない。照合を送る所は
// mnlic_verify_once の 1 か所だけで、番号は送る直前に take_pin で取り出す (呼び出し元の控えは
// そこで消える)。失敗しても打ち直さない (間違えると試行回数が減り、閉塞する)
namespace {

constexpr uint8_t kMnlicSelectAp[] = {0x00, 0xA4, 0x04, 0x0C, 0x10, 0xA0, 0x00, 0x00, 0x02, 0x31, 0x06,
                                      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00};
constexpr uint8_t kMnlicSelectWef01[] = {0x00, 0xA4, 0x02, 0x0C, 0x02, 0x00, 0x1A};
constexpr uint8_t kMnlicReadWef01[]   = {0x00, 0xB0, 0x00, 0x00, 0x03};
// ボディなしの VERIFY = 残り回数の問い合わせ (回数は減らない)。照合鍵は IEF01 (EF-ID 0006) なので
// P2 は短縮 EF-ID 6 の指定 (0x86)。別添3-1 の例の 0x82 は実機のカードで 6A82 だった。0x86 が通らない
// カードの控えとして、IEF01 を選んでからカレント EF の指定 (0x80) で聞く。
// **ほかの P2 は試さない** (別の鍵に当たらないように)
constexpr uint8_t kMnlicTriesLeftSfi[] = {0x00, 0x20, 0x00, 0x86};
constexpr uint8_t kMnlicSelectIef01[]  = {0x00, 0xA4, 0x02, 0x0C, 0x02, 0x00, 0x06};
constexpr uint8_t kMnlicTriesLeftCur[] = {0x00, 0x20, 0x00, 0x80};
constexpr uint8_t kMnlicSelectWef02[] = {0x00, 0xA4, 0x02, 0x0C, 0x02, 0x00, 0x1B};
// WEF02 を読む上限 (1 回のバイト数・位置・回数・時間)
constexpr size_t kMnlicChunk       = 128;
constexpr size_t kMnlicMaxPos      = 4096;
constexpr int32_t kMnlicMaxReads   = 40;
constexpr uint32_t kMnlicReadMaxMs = 4000;

RelayLayer g_mnlic_layer;

void mnlic_wipe(void* p, size_t n)
{
    volatile uint8_t* v = static_cast<volatile uint8_t*>(p);
    while (n--) {
        *v++ = 0;
    }
}

// 送受信の途中でライブラリが作った写しを潰す: 使い終わった stack と、返却済みの小さい heap
// (I2C の送信は 1 回ごとに std::vector へ写す)。heap は同じ大きさを取り直して 0 にする
__attribute__((noinline)) void mnlic_scrub()
{
    uint8_t stack[2048];
    mnlic_wipe(stack, sizeof(stack));
    void* heap[32];
    for (auto& h : heap) {
        h = std::malloc(12);
        if (h) {
            mnlic_wipe(h, 12);
        }
    }
    for (auto& h : heap) {
        std::free(h);
    }
}

// WUPB → ATTRIB。NFCLayerB::select() は ATQB をログに出すので使わない。0 = 成功
int mnlic_open(m5::nfc::b::PICC& picc, const uint32_t budget_end)
{
    uint16_t len = m5::nfc::b::ATQB_LENGTH;
    while (!g_nfc_b->wakeup(picc.atqb, len)) {
        if (static_cast<int32_t>(budget_end - static_cast<uint32_t>(m5::utility::millis())) <= 0) {
            return -2;  // カード無し
        }
        len = m5::nfc::b::ATQB_LENGTH;
    }
    if (!picc.isISO14443_4()) {
        return -4;
    }
    // ATTRIB: PUPI, PARAM1=0, PARAM2=FSDI (106k), PARAM3=protocol type, PARAM4=CID 0
    uint8_t cmd[9] = {0x1D};
    std::memcpy(cmd + 1, picc.pupi, 4);
    cmd[6] = std::min<uint8_t>(8, picc.maximumFrameLengthBits());
    cmd[7] = picc.protocol[1] & 0x0F;
    uint8_t rx[16]{};
    uint16_t rx_len = sizeof(rx);
    return (g_nfc_b->transceive(rx, rx_len, cmd, sizeof(cmd), 300U) && rx_len) ? 0 : -3;
}

// 1 往復。0 = 9000、>0 = それ以外の SW、-5 送受信失敗、-8 持ち時間切れ、-9 応答が短い。
// transceiveAPDU は 61xx / 6Cxx で命令を自分で足すので使わない。再送もしない (max_retries=0)
int mnlic_send(m5::nfc::isodep::IsoDEP& dep, const uint8_t* cmd, const uint16_t cmd_len, uint8_t* rx, uint16_t& rx_len,
               const uint32_t fwt_ms = 500U)
{
    const m5::nfc::isodep::policy_t policy{fwt_ms, /*wtx_max_ms=*/5000U, /*max_retries=*/0};
    if (!dep.transceiveINF(rx, rx_len, cmd, cmd_len, nullptr, &policy)) {
        return g_mnlic_layer.expired() ? -8 : -5;
    }
    if (rx_len < 2) {
        return -9;
    }
    const int sw = (rx[rx_len - 2] << 8) | rx[rx_len - 1];
    return sw == 0x9000 ? 0 : sw;
}

// 照合を 1 回だけ送る。p2 は残り回数を返したのと同じ指定。番号が無い (期限切れ) なら送らずに -10。
// 応答を取り損ねると成否が分からないまま 1 回使うので、待ちはカードの FWT より長く取る
int mnlic_verify_once(m5::nfc::isodep::IsoDEP& dep, const uint8_t p2, const uint8_t fwi, int (*take_pin)(uint8_t*),
                      int32_t& sent)
{
    uint8_t cmd[9] = {0x00, 0x20, 0x00, p2, 0x04};
    if (!take_pin(cmd + 5)) {
        return -10;
    }
    sent = 1;
    uint8_t rx[16]{};
    uint16_t rx_len = sizeof(rx);
    g_mnlic_layer.start(*g_nfc_b, 6000U);
    const int rc = mnlic_send(dep, cmd, sizeof(cmd), rx, rx_len,
                              std::max<uint32_t>(500U, m5::nfc::isodep::fwi_to_ms(fwi, 13.56e6f) + 100U));
    mnlic_wipe(cmd, sizeof(cmd));
    return rc;
}

struct MnlicOut {
    int32_t step;  // 止まった所: 0=open 1=ap 2=ef 3=read 4=left 5=verify 6=ef2 7=read2
    int32_t pin;   // 1=設定あり 0=設定なし -1=不明
    int32_t left;  // 照合の残り回数 (-1=不明)
    int32_t fwi;   // ATQB の値 (-1=不明)
    int32_t open_ms;
    int32_t total_ms;
    int32_t sent;  // 照合を送ったか
    int32_t p2;    // 残り回数を返した P2 (0x86 / 0x80、0=どちらも返さない)
    int32_t reads;  // WEF02 を読んだ回数
    int32_t done;   // WEF02 を EB (か、それより後のタグ) までたどり終えたか
    char expiry[8];
    char number[16];
    char got[3][8];  // E9 / EA / EB。数字 7 桁か "*******"、空か項目なしは "-"、ほかの形は "?"
};

// WEF02 の TLV を順にたどり、C5 (有効期間の末日、数字 7 桁)、E7 (免許情報記録番号、数字 12 桁)、
// E9〜EB (免許の年月日) を写す。
// 間にある条件・備考・欠字は長さが決まっていないので、位置は決め打ちしない。目的でない値は
// 長さの分だけ飛ばす (次の見出しが窓に入っていれば読み直さない)。タグは昇順なので、EB で止まるか、
// それより後のタグに当たったら終える — 免許の種類や写真は読みに行かない。
// 0 = C5 と E7 が見つかった (年月日の有無は問わない)、-9 = 足りない
int mnlic_read_wef02(m5::nfc::isodep::IsoDEP& dep, uint8_t (&win)[kMnlicChunk + 2], MnlicOut& out)
{
    size_t base = 0, have = 0;  // 窓にある範囲 [base, base + have)
    // [at, at + len) を窓に入れる
    const auto need = [&](const size_t at, const size_t len) -> int {
        if (at >= base && at + len <= base + have) {
            return 0;
        }
        have = 0;
        if (at + len > kMnlicMaxPos || out.reads >= kMnlicMaxReads) {
            return -9;
        }
        const size_t le     = std::min(kMnlicChunk, kMnlicMaxPos - at);
        const uint8_t cmd[] = {0x00, 0xB0, static_cast<uint8_t>(at >> 8), static_cast<uint8_t>(at),
                               static_cast<uint8_t>(le)};
        uint16_t rx_len     = sizeof(win);
        ++out.reads;
        const int rc = mnlic_send(dep, cmd, sizeof(cmd), win, rx_len);
        if (rc != 0) {
            return rc == -8 ? -9 : rc;
        }
        base = at;
        have = std::min<size_t>(rx_len - 2U, le);
        return len <= have ? 0 : -9;
    };
    const auto digits = [&](const size_t at, const size_t len, char* to) {
        const uint8_t* p = win + (at - base);
        const bool ok    = std::all_of(p, p + len, [](uint8_t c) { return c >= '0' && c <= '9'; });
        if (ok) {
            std::memcpy(to, p, len);
        }
        return ok;
    };
    const auto finish = [&]() {
        out.done = 1;
        return (out.expiry[0] && out.number[0]) ? 0 : -9;
    };
    for (auto& g : out.got) {
        g[0] = '-';
    }

    size_t pos = 0;
    for (;;) {
        int rc = need(pos, 2);
        if (rc != 0) {
            return rc;
        }
        const uint8_t tag = win[pos - base];
        size_t len        = win[pos - base + 1];
        size_t head       = 2;
        if (tag >= 0xEC || tag == 0x01) {
            return finish();  // 0x01 は 2 バイトのタグ (0x100〜) の先頭
        }
        if (tag < 0xC1) {
            return -9;
        }
        if (len == 0x82) {
            head = 4;
            rc   = need(pos, head);
            if (rc != 0) {
                return rc;
            }
            len = static_cast<size_t>(win[pos - base + 2] << 8) | win[pos - base + 3];
        } else if (len & 0x80) {
            return -9;
        }
        if (pos + head + len > kMnlicMaxPos) {
            return -9;
        }
        if ((tag == 0xC5 && len == 7) || (tag == 0xE7 && len == 12)) {
            rc = need(pos, head + len);
            if (rc != 0) {
                return rc;
            }
            digits(pos + head, len, tag == 0xC5 ? out.expiry : out.number);
        }
        if (tag >= 0xE9 && len != 0) {
            char* to = out.got[tag - 0xE9];
            to[0]    = '?';
            if (len == 7) {
                rc = need(pos, head + len);
                if (rc != 0) {
                    return rc;
                }
                if (!digits(pos + head, len, to)) {
                    const uint8_t* p = win + (pos + head - base);
                    if (std::all_of(p, p + len, [](uint8_t c) { return c == '*'; })) {
                        std::memcpy(to, p, len);  // 取得年月日が不明
                    }
                }
            }
        }
        if (tag == 0xEB) {
            return finish();
        }
        pos += head + len;
    }
}

int mnlic_run(m5::nfc::isodep::IsoDEP& dep, MnlicOut& out, int (*take_pin)(uint8_t*))
{
    uint8_t rx[kMnlicChunk + 2]{};
    uint16_t rx_len = 0;
    const auto send = [&](const int32_t step, const uint8_t* cmd, const uint16_t len) {
        out.step = step;
        rx_len   = sizeof(rx);
        return mnlic_send(dep, cmd, len, rx, rx_len);
    };

    g_mnlic_layer.start(*g_nfc_b, 1500U);
    int rc = send(1, kMnlicSelectAp, sizeof(kMnlicSelectAp));
    if (rc == 0) {
        rc = send(2, kMnlicSelectWef01, sizeof(kMnlicSelectWef01));
    }
    if (rc == 0) {
        rc = send(3, kMnlicReadWef01, sizeof(kMnlicReadWef01));
    }
    if (rc != 0) {
        return rc;
    }
    if (rx_len != 5 || rx[0] != 0xC1 || rx[1] != 0x01) {
        return -9;
    }
    out.pin = rx[2] & 0x01;
    if (out.pin != 1) {
        return 0;
    }

    const auto is_count = [](const int sw) { return sw > 0 && (sw & 0xFFF0) == 0x63C0; };
    g_mnlic_layer.start(*g_nfc_b, 2000U);
    rc     = send(4, kMnlicTriesLeftSfi, sizeof(kMnlicTriesLeftSfi));
    out.p2 = is_count(rc) ? kMnlicTriesLeftSfi[3] : 0;
    if (rc >= 0 && !is_count(rc)) {
        rc = send(4, kMnlicSelectIef01, sizeof(kMnlicSelectIef01));
        if (rc == 0) {
            rc     = send(4, kMnlicTriesLeftCur, sizeof(kMnlicTriesLeftCur));
            out.p2 = is_count(rc) ? kMnlicTriesLeftCur[3] : 0;
        }
    }
    if (!is_count(rc)) {
        return rc == 0 ? 0x9000 : rc;
    }
    out.left = rc & 0x0F;
    if (take_pin == nullptr) {
        return 0;
    }
    if (out.left != 10) {
        return rc;  // 残り 10 回でなければ送らない
    }

    rc = mnlic_verify_once(dep, static_cast<uint8_t>(out.p2), static_cast<uint8_t>(out.fwi), take_pin, out.sent);
    mnlic_scrub();
    if (rc == -10) {
        return rc;
    }
    out.step = 5;
    if (rc != 0) {
        out.left = is_count(rc) ? (rc & 0x0F) : -1;
        return rc;
    }

    g_mnlic_layer.start(*g_nfc_b, kMnlicReadMaxMs);
    rc = send(6, kMnlicSelectWef02, sizeof(kMnlicSelectWef02));
    if (rc == 0) {
        out.step = 7;
        rc       = mnlic_read_wef02(dep, rx, out);
    }
    mnlic_wipe(rx, sizeof(rx));
    mnlic_scrub();
    return rc;
}

}  // namespace

// take_pin: NULL なら残り回数まで。照合の直前に 1 回だけ呼び、4 桁を書いて 1 を返す (無ければ 0)。
// 戻り値: 0=最後まで読めた, >0=カードが返した SW, -1 未初期化, -2 カード無し, -3 ATTRIB 失敗,
//   -4 ISO14443-4 非対応, -5 送受信失敗, -8 持ち時間切れ, -9 応答の形が違う, -10 番号の期限切れ
extern "C" int nfc_shim_mnlic_probe(MnlicOut* out, int (*take_pin)(uint8_t*))
{
    if (out == nullptr) {
        return -1;
    }
    *out     = {};
    out->pin = out->left = out->fwi = -1;
    if (!g_ready) {
        return -1;
    }
    close_a_session();
    g_units.update();
    ensure_mode(m5::nfc::NFC::B);

    const uint32_t t0  = m5::utility::millis();
    const auto elapsed = [t0]() {
        return static_cast<int32_t>(static_cast<uint32_t>(m5::utility::millis()) - t0);
    };
    m5::nfc::b::PICC picc{};
    int rc = mnlic_open(picc, t0 + 100U);
    if (rc != -2) {
        out->fwi = (picc.protocol[2] >> 4) & 0x0F;
    }
    out->open_ms = out->total_ms = elapsed();

    if (rc == 0) {
        m5::nfc::isodep::config_t cfg{};
        cfg.fsc              = picc.maximumFrameLength();
        cfg.pcd_max_frame_tx = cfg.pcd_max_frame_rx = m5::nfc::isodep::MAX_FRAME_SIZE;
        m5::nfc::isodep::IsoDEP dep{g_mnlic_layer, cfg};
        rc            = mnlic_run(dep, *out, take_pin);
        out->total_ms = elapsed();
        // deactivate() は失敗すると PUPI をログに出すので、DESELECT だけを送る
        (void)g_nfc_b->deselect(picc.pupi);
    }
    if (rc != -2) {
        reset_rf_field();  // 理由は nfc_shim_read_license_expiry と同じ
        m5::utility::delay(60);
    }
    return rc;
}

extern "C" int nfc_shim_isodep_a_close(void)
{
    close_a_session();
    return 0;
}
