//! NVS に永続化される設定。
//!
//! 現状は画面向き (rotation) のみ。ホストリンクの `ROTATE` コマンドで変更され、
//! 次回起動時も維持される。キオスクの設置向き (壁掛け・逆さ付け等) への対応。

use std::sync::{Arc, Mutex};

use alc_hub_core::bp_bonds::{self, BpBond};
use alc_hub_core::cfg::{DeviceConfig, WifiConfig};
use alc_hub_core::protocol::{valid_rotation, Bus5vMode};
use anyhow::Result;
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};

const NAMESPACE: &str = "alcui";
const KEY_ROTATION: &str = "rotation";
const KEY_WIFI_SSID: &str = "wifi_ssid";
const KEY_WIFI_PASS: &str = "wifi_pass";
/// 測定ログ (改行区切りの直近測定) を保存する NVS キー
const KEY_MEAS_LOG: &str = "meas_log";
/// 永続化する測定ログの最大行数 (NVS 文字列サイズを抑える)
const MAX_LOG_LINES: usize = 20;
// auth-worker device credential (ippoan/alc-app-s3#20)。
// device_secret は秘密のため DeviceConfig (CFG GET) には決して含めない。
const KEY_DEV_ID: &str = "dev_id";
const KEY_DEV_SECRET: &str = "dev_secret";
const KEY_DEV_TENANT: &str = "dev_tenant";
/// 警告デバイス (VoiceS3R) の管理者認証用 ed25519 秘密鍵 (32 B の seed)。
/// **この値を返す関数以外は作らない** — USB には公開鍵と署名しか出さない
/// (Refs #205)
const KEY_ALARM_SK: &str = "alarm_sk";
/// auth-worker ベース URL の上書き (staging テスト用、`AUTH URL` コマンド)
const KEY_AUTH_URL: &str = "auth_url";
// WS 送信 (cf-alc-recorder、ippoan/alc-app-s3#21)
/// 未 ack の送信キュー (1 行 1 件の改行区切り)。**専用パーティション punchq を
/// 持たない機のフォールバック先** (#142、hub-drivers/punchq.rs の
/// LegacyStringStore)。punchq がある機では移行後に空文字になる
const KEY_WS_QUEUE: &str = "ws_queue";
/// seq 採番カウンタ。ack 後も再利用しない (サーバ側 UNIQUE 冪等化のため)
const KEY_WS_SEQ: &str = "ws_seq";
/// 起動カウンタ (点呼セッション ID の前置に使う、Refs #112)
const KEY_BOOT_ID: &str = "boot_id";
/// 直近 8 回の reset 理由の履歴 (u64 1 キーに詰める、Refs #211)
const KEY_RESET_HIST: &str = "reset_hist";
/// OTA 直後の image を前の image へ戻したときの証跡 (1 行の文字列、Refs #217)。
/// 戻す直前に書き、戻った先の起動で ws_uplink::start が EVT に出して消す
const KEY_OTA_ROLLBACK: &str = "ota_rollback";
/// シリアル OTA (`OTA SERIAL`) で入れた image が `OTA CONFIRM` を待っている印
/// (u8、Refs #279)。書いた直後の起動で 10 分以内に確定されなければ前の image に
/// 戻す (`alc_hub_drivers::ota::spawn_serial_confirm_watch`)
const KEY_OTA_SERIAL: &str = "ota_serial";
/// cf-alc-recorder WS URL の上書き (`WS URL` コマンド)
const KEY_WS_URL: &str = "ws_url";
/// 環境センサーの送り先の上書き (`ENV URL` コマンド)
const KEY_ENV_URL: &str = "env_url";
/// 環境センサー端末の鍵 (`ENV TOKEN` コマンド。hex 64 文字)
const KEY_ENV_TOKEN: &str = "env_token";
/// プリンター宛先 host:port (印刷ブリッジ、`PRINTER ADDR` コマンド。#38)
const KEY_PRINTER_ADDR: &str = "printer_addr";
/// Windows GW (alc-gw) ハブの WS URL (`GW URL` コマンド。alc-app#120)
const KEY_GW_URL: &str = "gw_url";
/// 点呼に血圧を含めるか (u8 0/1。未設定 = 0 = 保留、tenko.rs)
const KEY_TENKO_BP: &str = "tenko_bp";
/// Omron 血圧計 (HEM-6231T) を拾うか (`OMRON BP ON|OFF`)。未設定は false
const KEY_OMRON_BP: &str = "omron_bp";
/// M-Bus 5V を Core 側から出すか (`BUS5V AUTO|ON|OFF`。u8 は `Bus5vMode::to_u8`)。
/// ★**キー名と値の対応を変えないこと** — #203 でこの設定を読む側だけが消えた
/// あいだも NVS の値は消えていないので、現場が設定した `OFF` (=2) が残っている
/// 端末がある (#254)
const KEY_BUS5V: &str = "bus5v";
/// 血圧計としてボンドした機器の一覧 (形は [`alc_hub_core::bp_bonds`]、Refs #249)。**真偽値ではない** — 「血圧計がボンドされているか」は、この記録が
/// NimBLE のボンド一覧にまだ居るかで毎回決める
/// ([`alc_hub_core::bp_bonds::any_bonded`])。`OMRON BP ON|OFF` (意思設定) とは別物で、
/// こちらは**観測された**ボンド状態を答えるためだけに在る (`AUTH SIGNBP`)
const KEY_BP_BONDS: &str = "bp_bonds";
/// 1 台だけを覚えていた前の版の記録 (アドレス 6 B)。読むだけで、書くときに消す
const KEY_BP_BOND_OLD: &str = "bp_bond";

#[derive(Clone)]
pub struct Settings {
    nvs: Arc<Mutex<EspNvs<NvsDefault>>>,
}

impl Settings {
    pub fn new(partition: EspDefaultNvsPartition) -> Result<Self> {
        let nvs = EspNvs::new(partition, NAMESPACE, true)?;
        Ok(Self {
            nvs: Arc::new(Mutex::new(nvs)),
        })
    }

    /// 画面向き (0 / 90 / 180 / 270 度)。未設定・不正値は 0。
    pub fn rotation(&self) -> u16 {
        let Ok(nvs) = self.nvs.lock() else { return 0 };
        match nvs.get_u16(KEY_ROTATION) {
            Ok(Some(v)) if valid_rotation(v) => v,
            _ => 0,
        }
    }

    pub fn set_rotation(&self, deg: u16) -> Result<()> {
        anyhow::ensure!(valid_rotation(deg), "不正な角度: {deg}");
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_u16(KEY_ROTATION, deg)?;
        Ok(())
    }

    /// 保存済み Wi-Fi 認証情報 (SSID, パスワード)。未設定は None
    pub fn wifi_credentials(&self) -> Option<(String, String)> {
        let nvs = self.nvs.lock().ok()?;
        let mut ssid_buf = [0u8; 64];
        let ssid = nvs.get_str(KEY_WIFI_SSID, &mut ssid_buf).ok()??.to_string();
        if ssid.is_empty() {
            return None;
        }
        let mut pass_buf = [0u8; 96];
        let pass = nvs
            .get_str(KEY_WIFI_PASS, &mut pass_buf)
            .ok()
            .flatten()
            .unwrap_or_default()
            .to_string();
        Some((ssid, pass))
    }

    /// Wi-Fi 認証情報を保存 (Improv Wi-Fi Serial から呼ばれる)
    pub fn set_wifi_credentials(&self, ssid: &str, password: &str) -> Result<()> {
        anyhow::ensure!(!ssid.is_empty() && ssid.len() <= 32, "SSID は 1〜32 バイト");
        anyhow::ensure!(password.len() <= 64, "パスワードは 64 バイト以下");
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_str(KEY_WIFI_SSID, ssid)?;
        nvs.set_str(KEY_WIFI_PASS, password)?;
        Ok(())
    }

    /// 永続化された測定ログ (古い→新しい)。リブートしても残る。
    pub fn measurement_log(&self) -> Vec<String> {
        let Ok(nvs) = self.nvs.lock() else {
            return Vec::new();
        };
        let mut buf = [0u8; 2048];
        match nvs.get_str(KEY_MEAS_LOG, &mut buf) {
            Ok(Some(s)) if !s.is_empty() => s.lines().map(str::to_string).collect(),
            _ => Vec::new(),
        }
    }

    /// 測定ログに 1 行追記し、直近 MAX_LOG_LINES 行だけ NVS に残す。
    /// recorder スレッドから呼ばれる (BLE コールバックからは呼ばない)。
    pub fn append_measurement_log(&self, line: &str) {
        let mut lines = self.measurement_log();
        lines.push(line.to_string());
        let start = lines.len().saturating_sub(MAX_LOG_LINES);
        let kept = lines[start..].join("\n");
        if let Ok(nvs) = self.nvs.lock() {
            if let Err(e) = nvs.set_str(KEY_MEAS_LOG, &kept) {
                log::warn!("settings: 測定ログ保存失敗: {e:?}");
            }
        }
    }

    /// auth-worker device credential (device_id, device_secret)。未登録は None。
    /// secret はホストへ出力しないこと (CFG GET にも含めない)
    pub fn device_credential(&self) -> Option<(String, String)> {
        let nvs = self.nvs.lock().ok()?;
        let mut id_buf = [0u8; 64];
        let id = nvs.get_str(KEY_DEV_ID, &mut id_buf).ok()??.to_string();
        if id.is_empty() {
            return None;
        }
        let mut sec_buf = [0u8; 128];
        let secret = nvs.get_str(KEY_DEV_SECRET, &mut sec_buf).ok()??.to_string();
        if secret.is_empty() {
            return None;
        }
        Some((id, secret))
    }

    /// credential に紐づく tenant_id (AUTH STATUS / WS 送信用)。未登録は None
    pub fn device_tenant(&self) -> Option<String> {
        let nvs = self.nvs.lock().ok()?;
        let mut buf = [0u8; 64];
        let t = nvs.get_str(KEY_DEV_TENANT, &mut buf).ok()??.to_string();
        (!t.is_empty()).then_some(t)
    }

    /// ペアリング承認後に 1 回だけ受け取れる credential を保存する
    pub fn set_device_credential(&self, id: &str, secret: &str, tenant: &str) -> Result<()> {
        anyhow::ensure!(!id.is_empty() && id.len() < 64, "device_id が不正です");
        anyhow::ensure!(
            !secret.is_empty() && secret.len() < 128,
            "device_secret が不正です"
        );
        anyhow::ensure!(tenant.len() < 64, "tenant_id が不正です");
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_str(KEY_DEV_ID, id)?;
        nvs.set_str(KEY_DEV_SECRET, secret)?;
        nvs.set_str(KEY_DEV_TENANT, tenant)?;
        Ok(())
    }

    /// 保存済み credential を破棄する (`AUTH UNPAIR`)。サーバ側の revoke は
    /// operator が auth-worker 側で行う
    pub fn clear_device_credential(&self) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.remove(KEY_DEV_ID)?;
        nvs.remove(KEY_DEV_SECRET)?;
        nvs.remove(KEY_DEV_TENANT)?;
        Ok(())
    }

    /// 警告デバイスの ed25519 秘密鍵 (32 B の seed)。未生成は None。
    /// **呼び出し側もこの値を USB に出さないこと** — `AUTH PUBKEY` / `AUTH SIG`
    /// の応答は公開鍵と署名だけを含む (Refs #205)
    pub fn alarm_sk(&self) -> Option<[u8; 32]> {
        let nvs = self.nvs.lock().ok()?;
        let mut buf = [0u8; 32];
        let got = nvs.get_blob(KEY_ALARM_SK, &mut buf).ok()??;
        (got.len() == 32).then_some(buf)
    }

    /// 警告デバイスの ed25519 秘密鍵 (32 B の seed) を保存する
    /// (`AUTH KEYGEN`)。既存の有無は呼び出し側 (console.rs) が判定する
    pub fn set_alarm_sk(&self, seed: &[u8; 32]) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_blob(KEY_ALARM_SK, seed)?;
        Ok(())
    }

    /// auth-worker ベース URL (`AUTH URL` で上書き、既定は config 定数)
    pub fn auth_url(&self) -> String {
        let fallback = || crate::config::AUTH_WORKER_URL_DEFAULT.to_string();
        let Ok(nvs) = self.nvs.lock() else {
            return fallback();
        };
        let mut buf = [0u8; 128];
        match nvs.get_str(KEY_AUTH_URL, &mut buf) {
            Ok(Some(s)) if !s.is_empty() => s.to_string(),
            _ => fallback(),
        }
    }

    pub fn set_auth_url(&self, url: &str) -> Result<()> {
        anyhow::ensure!(
            (url.starts_with("https://") || url.starts_with("http://")) && url.len() < 128,
            "URL が不正です"
        );
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_str(KEY_AUTH_URL, url.trim_end_matches('/'))?;
        Ok(())
    }

    /// 未 ack の WS 送信キュー (punchq を持たない機のフォールバック先。
    /// punchq がある機では起動時の移行で空になる)
    pub fn ws_queue(&self) -> String {
        let Ok(nvs) = self.nvs.lock() else {
            return String::new();
        };
        let mut buf = [0u8; 4096];
        match nvs.get_str(KEY_WS_QUEUE, &mut buf) {
            Ok(Some(s)) => s.to_string(),
            _ => String::new(),
        }
    }

    pub fn set_ws_queue(&self, lines: &str) {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        if let Err(e) = nvs.set_str(KEY_WS_QUEUE, lines) {
            log::warn!("settings: WS キュー保存失敗: {e:?}");
        }
    }

    /// 起動カウンタを 1 つ進めて返す (Refs #112)。
    ///
    /// 点呼セッション ID の前置に使う。**起動のたびに必ず 1 回だけ呼ぶ** —
    /// これを飛ばすと再起動後のセッション ID が前回起動分と衝突し、サーバ側で
    /// 別々の点呼が 1 つに融合して見える。NVS 書き込みに失敗したら 0 を返す
    /// (その起動だけ ID が前回と重なり得るが、UI と測定は止めない = fail-open)。
    pub fn next_boot_id(&self) -> u32 {
        let Ok(nvs) = self.nvs.lock() else { return 0 };
        let next = nvs
            .get_u32(KEY_BOOT_ID)
            .ok()
            .flatten()
            .unwrap_or(0)
            .saturating_add(1);
        if let Err(e) = nvs.set_u32(KEY_BOOT_ID, next) {
            log::warn!("settings: boot_id 保存失敗: {e:?}");
            return 0;
        }
        next
    }

    /// 直近 8 回の reset 理由の履歴に今回の `code` を積んで NVS へ保存し、
    /// 新しい詰め込み値を返す (Refs #211)。
    ///
    /// 本番機の再起動ループを後から切り分けるための計装 — 直近 1 回だけでは
    /// ループを止めた操作 (USB 抜き) による reset で上書きされてしまうため、
    /// 直近 8 回を持ち回す。lock が取れない / 保存に失敗しても、
    /// **計算済みの値をそのまま返す** (`next_boot_id` と異なり 0 にフォールバック
    /// しない — 保存できなくても get_log の応答には積みたいため)。
    pub fn push_reset_history(&self, code: i32) -> u64 {
        let Ok(nvs) = self.nvs.lock() else {
            log::warn!("settings: reset_hist lock 失敗");
            return alc_hub_core::boot_history::push(alc_hub_core::boot_history::EMPTY, code);
        };
        let packed = nvs
            .get_u64(KEY_RESET_HIST)
            .ok()
            .flatten()
            .unwrap_or(alc_hub_core::boot_history::EMPTY);
        let next = alc_hub_core::boot_history::push(packed, code);
        if let Err(e) = nvs.set_u64(KEY_RESET_HIST, next) {
            log::warn!("settings: reset_hist 保存失敗: {e:?}");
        }
        next
    }

    /// OTA rollback の証跡を 1 行保存する (Refs #217)。lock が取れない /
    /// 保存に失敗しても戻す動作は止めない (ログだけ出す)
    pub fn set_ota_rollback_note(&self, note: &str) {
        let Ok(nvs) = self.nvs.lock() else {
            log::warn!("settings: ota_rollback lock 失敗");
            return;
        };
        if let Err(e) = nvs.set_str(KEY_OTA_ROLLBACK, note) {
            log::warn!("settings: ota_rollback 保存失敗: {e:?}");
        }
    }

    /// OTA rollback の証跡を取り出して消す (Refs #217)。無ければ None
    pub fn take_ota_rollback_note(&self) -> Option<String> {
        let nvs = self.nvs.lock().ok()?;
        let mut buf = [0u8; 128];
        let note = nvs.get_str(KEY_OTA_ROLLBACK, &mut buf).ok()??.to_string();
        if let Err(e) = nvs.remove(KEY_OTA_ROLLBACK) {
            log::warn!("settings: ota_rollback 削除失敗: {e:?}");
        }
        (!note.is_empty()).then_some(note)
    }

    /// シリアル OTA の確定待ちの印が立っているか (Refs #279)。未設定は false
    pub fn ota_serial_pending(&self) -> bool {
        self.nvs
            .lock()
            .ok()
            .and_then(|nvs| nvs.get_u8(KEY_OTA_SERIAL).ok().flatten())
            .map_or(false, |v| v != 0)
    }

    /// シリアル OTA の確定待ちの印を立てる / 消す (Refs #279)
    pub fn set_ota_serial_pending(&self, pending: bool) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        if pending {
            nvs.set_u8(KEY_OTA_SERIAL, 1)?;
        } else {
            nvs.remove(KEY_OTA_SERIAL)?;
        }
        Ok(())
    }

    /// WS 送信の seq 採番カウンタ (未保存は 0)
    pub fn ws_last_seq(&self) -> u64 {
        let Ok(nvs) = self.nvs.lock() else { return 0 };
        nvs.get_u64(KEY_WS_SEQ).ok().flatten().unwrap_or(0)
    }

    pub fn set_ws_last_seq(&self, seq: u64) {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        if let Err(e) = nvs.set_u64(KEY_WS_SEQ, seq) {
            log::warn!("settings: WS seq 保存失敗: {e:?}");
        }
    }

    /// cf-alc-recorder の WS URL (`WS URL` で上書き、既定は config 定数)
    pub fn ws_url(&self) -> String {
        let fallback = || crate::config::RECORDER_WS_URL_DEFAULT.to_string();
        let Ok(nvs) = self.nvs.lock() else {
            return fallback();
        };
        let mut buf = [0u8; 160];
        match nvs.get_str(KEY_WS_URL, &mut buf) {
            Ok(Some(s)) if !s.is_empty() => s.to_string(),
            _ => fallback(),
        }
    }

    /// 環境センサーの送り先 (`ENV URL` で上書き、既定は config 定数)
    pub fn env_url(&self) -> String {
        self.env_str(KEY_ENV_URL)
            .unwrap_or_else(|| crate::config::ENV_URL_DEFAULT.to_string())
    }

    /// 環境センサー端末の鍵。未設定なら None (送らない)
    pub fn env_token(&self) -> Option<String> {
        self.env_str(KEY_ENV_TOKEN)
    }

    fn env_str(&self, key: &str) -> Option<String> {
        let nvs = self.nvs.lock().ok()?;
        let mut buf = [0u8; 160];
        let s = nvs.get_str(key, &mut buf).ok()??;
        (!s.is_empty()).then(|| s.to_string())
    }

    /// `ENV …` を保存する (値の形は `EnvCommand::parse` が検査済み)
    pub fn set_env(&self, command: &alc_hub_core::env::EnvCommand) -> Result<()> {
        use alc_hub_core::env::EnvCommand;
        let nvs = self.nvs.lock().expect("settings nvs lock");
        match command {
            EnvCommand::Url(url) => nvs.set_str(KEY_ENV_URL, url)?,
            EnvCommand::Token(token) => nvs.set_str(KEY_ENV_TOKEN, token)?,
        }
        Ok(())
    }

    pub fn set_ws_url(&self, url: &str) -> Result<()> {
        anyhow::ensure!(
            (url.starts_with("wss://") || url.starts_with("ws://")) && url.len() < 160,
            "URL が不正です"
        );
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_str(KEY_WS_URL, url)?;
        Ok(())
    }

    /// プリンター宛先 host:port (`PRINTER ADDR` で保存)。未設定は None
    pub fn printer_addr(&self) -> Option<String> {
        let nvs = self.nvs.lock().ok()?;
        let mut buf = [0u8; 128];
        let addr = nvs.get_str(KEY_PRINTER_ADDR, &mut buf).ok()??.to_string();
        (!addr.is_empty()).then_some(addr)
    }

    pub fn set_printer_addr(&self, addr: &str) -> Result<()> {
        anyhow::ensure!(
            alc_hub_core::printer::valid_addr(addr) && addr.len() < 128,
            "宛先が不正です (host:port)"
        );
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_str(KEY_PRINTER_ADDR, addr)?;
        Ok(())
    }

    /// Windows GW (alc-gw) ハブの WS URL (`GW URL` で保存)。未設定は None =
    /// GW 連携無効
    pub fn gw_url(&self) -> Option<String> {
        let nvs = self.nvs.lock().ok()?;
        let mut buf = [0u8; 160];
        let url = nvs.get_str(KEY_GW_URL, &mut buf).ok()??.to_string();
        (!url.is_empty()).then_some(url)
    }

    pub fn set_gw_url(&self, url: &str) -> Result<()> {
        anyhow::ensure!(
            (url.starts_with("ws://") || url.starts_with("wss://")) && url.len() < 160,
            "URL が不正です"
        );
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_str(KEY_GW_URL, url)?;
        Ok(())
    }

    /// 点呼に血圧を含めるか (`TENKO BP ON|OFF`)。未設定は false (体温 + アルコールのみ)
    pub fn tenko_bp(&self) -> bool {
        self.nvs
            .lock()
            .ok()
            .and_then(|nvs| nvs.get_u8(KEY_TENKO_BP).ok().flatten())
            .map_or(false, |v| v != 0)
    }

    pub fn set_tenko_bp(&self, enabled: bool) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_u8(KEY_TENKO_BP, u8::from(enabled))?;
        Ok(())
    }

    /// M-Bus 5V を Core 側から出すか (`BUS5V AUTO|ON|OFF`)。未設定・未知の値は
    /// `Auto` (= #203 以降の固定動作) なので、設定したことのない端末の挙動は
    /// 変わらない (#254)
    pub fn bus5v(&self) -> Bus5vMode {
        self.nvs
            .lock()
            .ok()
            .and_then(|nvs| nvs.get_u8(KEY_BUS5V).ok().flatten())
            .map_or(Bus5vMode::Auto, Bus5vMode::from_u8)
    }

    pub fn set_bus5v(&self, mode: Bus5vMode) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_u8(KEY_BUS5V, mode.to_u8())?;
        Ok(())
    }

    /// Omron 血圧計 (HEM-6231T) を拾うか (`OMRON BP ON|OFF`)。未設定は false
    pub fn omron_bp(&self) -> bool {
        self.nvs
            .lock()
            .ok()
            .and_then(|nvs| nvs.get_u8(KEY_OMRON_BP).ok().flatten())
            .map_or(false, |v| v != 0)
    }

    pub fn set_omron_bp(&self, enabled: bool) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        nvs.set_u8(KEY_OMRON_BP, u8::from(enabled))?;
        Ok(())
    }

    /// 血圧計としてボンドした機器の一覧。血圧計かどうかは**ペアリングの時点で**
    /// `match_target` が確定させている (Refs #249)
    pub fn bp_bonds(&self) -> Vec<BpBond> {
        let Ok(nvs) = self.nvs.lock() else {
            return Vec::new();
        };
        let mut buf = [0u8; bp_bonds::ENCODED_MAX];
        if let Ok(Some(raw)) = nvs.get_blob(KEY_BP_BONDS, &mut buf) {
            return bp_bonds::decode(raw);
        }
        let mut addr = [0u8; 6];
        match nvs.get_blob(KEY_BP_BOND_OLD, &mut addr).map(|got| got.map(<[u8]>::len)) {
            Ok(Some(6)) => vec![BpBond {
                addr,
                model: String::new(),
            }],
            _ => Vec::new(),
        }
    }

    /// 一覧を書く。空なら記録ごと消す
    pub fn set_bp_bonds(&self, list: &[BpBond]) -> Result<()> {
        let nvs = self.nvs.lock().expect("settings nvs lock");
        if list.is_empty() {
            nvs.remove(KEY_BP_BONDS)?;
        } else {
            nvs.set_blob(KEY_BP_BONDS, &bp_bonds::encode(list))?;
        }
        nvs.remove(KEY_BP_BOND_OLD)?;
        Ok(())
    }

    /// 現在の設定を DeviceConfig にまとめる (CFG GET / エクスポート用)
    pub fn export(&self) -> DeviceConfig {
        DeviceConfig {
            rotation: Some(self.rotation()),
            wifi: self
                .wifi_credentials()
                .map(|(ssid, password)| WifiConfig { ssid, password }),
        }
    }

    /// DeviceConfig を適用する (CFG SET / インポート用)。
    /// 指定されたフィールドだけを更新する。
    pub fn apply(&self, cfg: &DeviceConfig) -> Result<()> {
        if let Some(deg) = cfg.rotation {
            self.set_rotation(deg)?;
        }
        if let Some(w) = &cfg.wifi {
            self.set_wifi_credentials(&w.ssid, &w.password)?;
        }
        Ok(())
    }
}
