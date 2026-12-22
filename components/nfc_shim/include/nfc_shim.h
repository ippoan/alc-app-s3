/*
 * NFC 検証用シム (Unit NFC / ST25R3916, issue #84 + plan/nfc-card-identity.md)。
 * M5UnitUnified (C++) を薄く包み、Rust から extern "C" で呼べるようにする。
 * I2C バスはこちら (C++/M5UnitUnified) 側で所有する (Rust 側は i2c1 を take しない)。
 */
#ifndef ALC_HUB_NFC_SHIM_H
#define ALC_HUB_NFC_SHIM_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * I2C バスを開き ST25R3916 を初期化する。
 * i2c_port: 0 or 1 (I2C_NUM_0 / I2C_NUM_1)。cores3 内部バス(電源IC/タッチ)と分離するため 1 を渡す。
 * sda_gpio / scl_gpio: DIN Base Port B の GPIO 番号。役割 (どちらが SDA/SCL か) は未確定のため
 * bring-up で入替えて試すこと。
 * 戻り値: 0=成功、非0=失敗 (I2C バスが ST25R3916 から ack を得られない等)。
 */
int nfc_shim_init(int i2c_port, int sda_gpio, int scl_gpio);

/**
 * sda_gpio / scl_gpio の向きで I2C の 0x08..0x77 を走査する。その場でバスを立てて消す —
 * nfc_shim_init より前に呼ぶこと (init がバスを立てた後は -1)。配線の向きと、何が居るかの判定用。
 * found に応答したアドレスを cap 個まで入れ、st25_err に 0x50 (ST25R3916) の probe の esp_err_t を入れる。
 * 戻り値: 応答したアドレスの数、負=バスを立てられない。
 */
int nfc_shim_scan(int i2c_port, int sda_gpio, int scl_gpio, unsigned char* found, int cap, int* st25_err);

/**
 * 交通系IC (Suica/PASMO 等, NFC-F) を1回ポーリングする。
 * 検出した場合 IDm を16進文字列(小文字なし、大文字16桁、終端NUL込み)で out_hex に書き込み、
 * 書き込んだ文字数 (NUL抜き) を返す。未検出は 0、エラーは負値。
 */
int nfc_shim_poll_felica_idm(char* out_hex, int out_cap);

/**
 * NFC-A (Type-A, NTAG21x/MIFARE 等) を1回ポーリングする。UID を16進文字列で
 * out_hex に書き込み、書き込んだ文字数 (NUL抜き) を返す。未検出は 0、エラーは負値。
 * 既知良品カード (スマホの Web NFC で反応確認済み等) での動作切り分け用
 */
int nfc_shim_poll_nfca_uid(char* out_hex, int out_cap);

/**
 * 従来 IC 運転免許証の MF 直下 EF 2F01 (共通データ要素) を PIN なしで読み、
 * 交付日・有効期限を "YYYYMMDD" 形式の文字列で返す (plan/nfc-card-identity.md の
 * BCD デコード規則、ippoan/AlcoholChecker の NfcReader.kt と同じ APDU シーケンス)。
 * 戻り値: 0=成功、非0=失敗 (カード無し/免許証以外/読み取り失敗)。
 *   -8 = ATQB の FWI が免許証プロファイル未満 (スマホの HCE 等)。ATTRIB せず即戻る (#155)
 */
int nfc_shim_read_license_expiry(char* out_issue, int issue_cap, char* out_expiry, int expiry_cap);

/**
 * Type-A (ISO14443-4/ISO-DEP) の汎用 APDU 送受信 (issue #105)。
 * WUPA→SELECT(RATS 込み)→APDU 送受信→HLTA を1セッションとして行い、
 * ISO14443-4 対応カード (RATS に応答するもの) にのみ動作する。
 * `cmd`/`cmd_len` に送信 APDU、`out`/`out_cap` に受信バッファを渡す —
 * AID 等プロトコル固有のバイト列は Rust 側が組み立てる (C++ 側にはハード
 * コードしない、Plan agent レビュー結果を反映)。
 * `nfc_shim_poll_nfca_uid()` の detect() は毎回 HLTA で終わり ISO-DEP
 * セッションが残らないため、この用途には使えない (新規セッションが必要)。
 * 実機確認の結果、電子車検証はこの Type-A 経路で応答することを確認した
 * (Android 実装 ippoan/AlcoholChecker の一次情報は Type-B 想定だったが
 * 実機の挙動と異なっていた)。
 * 戻り値: >=0 (受信バイト数、SW1SW2 込み) で成功、負値は失敗
 *   (-1=引数不正/未初期化, -2=カード無し, -3=SELECT/RATS 失敗,
 *    -4=ISO14443-4 非対応, -5=APDU 送受信失敗)。
 */
int nfc_shim_transceive_apdu_a(const uint8_t* cmd, int cmd_len, uint8_t* out, int out_cap);

/**
 * Type-A ISO-DEP セッションを開く: WUPA → SELECT (anti-collision + RATS) → ACTIVE のまま返す。
 * `nfc_shim_transceive_apdu_a` が 1 セッション 1 APDU で毎回カードを落とすのに対し、
 * こちらはセッションを開いたまま複数 APDU を往復させる (issue #110)。DESFire の
 * 「選択中アプリ」のような**活性化セッションに紐づく状態**を跨いで使うために必要。
 * 活性化のリトライ方針は nfc_shim_transceive_apdu_a と同じ (予算 100ms、途中死は
 * reset_rf_field + 60ms 後に再試行)。
 * out_ats/ats_cap: 省略可 (NULL/0)。RATS 応答 (ATS) の生バイトを写す。
 * 戻り値: >=0 成功 (写した ATS のバイト数。out_ats が NULL なら 0)
 *   -1 未初期化 / 引数不正, -2 カード無し, -3 SELECT/RATS 失敗,
 *   -4 ISO14443-4 非対応 (HLTA 済み)
 */
int nfc_shim_isodep_a_open(uint8_t* out_ats, int ats_cap);

/**
 * open 中のセッションで APDU を 1 往復。cmd の中身は呼び出し元 (Rust) が組む
 * (AID 等プロトコル固有のバイト列を C++ 側に置かない方針は上と同じ)。
 * fwt_ms: 応答待ち。カード (車検証) は 50、携帯の HCE は OS がアプリを起こすので長くする。
 * 戻り値: >=0 受信バイト数 (SW1SW2 込み), -1 引数不正 / 未初期化,
 *   -5 送受信失敗 (セッションは内部で close 済み), -7 セッション無し
 *   (未 open、または open から 1500ms を超えたので閉じた)
 */
int nfc_shim_isodep_a_transceive(const uint8_t* cmd, int cmd_len, uint8_t* out, int out_cap, uint32_t fwt_ms);

/**
 * DESELECT/HLTA → reset_rf_field。open していなければ何もしない。戻り値: 0 (常に。冪等)
 */
int nfc_shim_isodep_a_close(void);

/**
 * B モードへ戻す (電界 ON のまま。既に B なら何もしない)。Rust 側の
 * PollOrder::LicenseFirst が F/A の後に呼び、待機中のモードを B に揃える (#155 step 4)
 */
void nfc_shim_prepare_mode_b(void);

/**
 * アンテナ振幅を1回測定して返す (0-255、失敗時 -1)。カード接近の存在検知
 * 実験用 (issue #96 続き、2026-07-21)
 */
int nfc_shim_measure_amplitude(void);

/**
 * RFO-RFI 位相差を1回測定して返す (0-255、失敗時 -1)。スマホ等の振幅に
 * 出にくい対象の存在検知用 (2026-07-21)
 */
int nfc_shim_measure_phase(void);

#ifdef __cplusplus
}
#endif

#endif
