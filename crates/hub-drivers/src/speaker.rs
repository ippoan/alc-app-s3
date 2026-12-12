//! 内蔵スピーカー — **共通の再生ロジック** + **CoreS3 (AW88298) の初期化** (issue #101 PR2)。
//!
//! [`Sound`] / [`start_player`] / [`Speaker`] (`beep` / `feed_silence` /
//! `play_pcm_24k_mono`) は**ボード非依存**で、Atom VoiceS3R (ES8311) からも
//! そのまま使う。ボード依存なのはコーデックの初期化とアンプ有効化だけで、
//! VoiceS3R 側は [`crate::es8311`] にある (plan/standing-devices.md §2.3)。
//! 本ファイルに残る `init_amp` / `dump_regs` / `read_sysst` は **CoreS3 専用**。
//!
//! CoreS3 の内蔵スピーカーは AW88298 (I2C0, addr 0x36) が I2S 信号 (I2S_NUM_1,
//! BCK=G34 / WS=G33 / DOUT=G13) を増幅する構成。アンプの電源 (AXP2101 ALDO1)
//! は `board::power::init` が LCD/タッチ等と一緒に起動時に有効化しているが、
//! AW9523 P0 bit2 (アンプ有効化) は別物 — M5Unified の Speaker.begin() 相当の
//! 明示的な read-modify-write が必要 (2026-07-21 実機で無音を確認し追加)。
//!
//! レジスタ値は M5Unified (`M5Unified.cpp` の `_speaker_enabled_cb_cores3`、
//! MIT license) の CoreS3 初期化シーケンスを移植したもの。
//!
//! I2S DOUT=G13 は旧 LAN Module 13.2 の CS と同一ピンで排他だったが、
//! Base LAN PoE v1.2 (CS=G9、`lan.rs`) では競合しないため `lan` feature と
//! 同時に有効化できる。ただし Base 本体の DB9 (RS232/RS485 RX=G13) を
//! 使うと再び衝突する。

use anyhow::Result;
use esp_idf_svc::hal::delay::{FreeRtos, BLOCK};
use esp_idf_svc::hal::gpio::AnyIOPin;
use esp_idf_svc::hal::i2c::I2cDriver;
use esp_idf_svc::hal::i2s::{
    config::{Config, DataBitWidth, SlotMode, StdClkConfig, StdConfig, StdGpioConfig, StdSlotConfig},
    I2sDriver, I2sTx, I2S1,
};

const AW88298_ADDR: u8 = 0x36;
const AW9523_ADDR: u8 = 0x58;
/// AW9523 P0 出力レジスタ。bit2 = アンプ有効化 (M5Unified `_speaker_enabled_cb_cores3`)
const AW9523_REG_P0_OUTPUT: u8 = 0x02;
const AW9523_AMP_ENABLE_BIT: u8 = 0b0000_0100;
/// 48kHz 固定 (issue #102 実機切り分けで確定)。44.1kHz だと ESP32-S3 の
/// 分数分周 (160MHz/(44.1k×256)=14+76/441) の補正が約 5.8 サイクルごとに入る
/// 高ジッタ BCK になり、AW88298 の PLL がロックできず完全無音になる
/// (SYSST.PLLS が立たない)。48kHz (13+1/48、補正が 48 サイクルに 1 回) なら
/// 安定ロックし発音する。Arduino (M5Unified) が鳴っていたのも 48kHz
const SAMPLE_RATE_HZ: u32 = 48_000;

fn aw88298_write_reg(i2c: &mut I2cDriver, reg: u8, value: u16) -> Result<()> {
    // M5Unified 同様ビッグエンディアンで書く (aw88298_write_reg の __builtin_bswap16 相当)
    i2c.write(AW88298_ADDR, &[reg, (value >> 8) as u8, value as u8], BLOCK)?;
    Ok(())
}

fn aw88298_read_reg(i2c: &mut I2cDriver, reg: u8) -> Result<u16> {
    let mut buf = [0u8; 2];
    i2c.write_read(AW88298_ADDR, &[reg], &mut buf, BLOCK)?;
    Ok(u16::from_be_bytes(buf))
}

/// AW9523 の指定ビットだけを立てる (他ビットは read-modify-write で保持)。
/// `board::power::init` が同レジスタの他ビット (BUS_EN 等) を既に書いているため
/// 絶対値書き込みではなく OR で追加する (M5Unified の `bitOn` 相当)
fn aw9523_bit_on(i2c: &mut I2cDriver, reg: u8, mask: u8) -> Result<()> {
    let mut cur = [0u8; 1];
    i2c.write_read(AW9523_ADDR, &[reg], &mut cur, BLOCK)?;
    i2c.write(AW9523_ADDR, &[reg, cur[0] | mask], BLOCK)?;
    let mut after = [0u8; 1];
    i2c.write_read(AW9523_ADDR, &[reg], &mut after, BLOCK)?;
    log::info!("speaker: AW9523 reg=0x{reg:02X} before=0x{:02X} after=0x{:02X}", cur[0], after[0]);
    Ok(())
}

/// M5Unified の rate_tbl ルックアップ (`_speaker_enabled_cb_cores3`) の移植。
/// サンプリングレートに応じてレジスタ 0x06 の下位ビットを決める
fn reg0x06_value(sample_rate_hz: u32) -> u16 {
    const RATE_TBL: [u32; 10] = [4, 5, 6, 8, 10, 11, 15, 20, 22, 44];
    let rate = (sample_rate_hz + 1102) / 2205;
    let mut idx = 0usize;
    while idx < RATE_TBL.len() - 1 && rate > RATE_TBL[idx] {
        idx += 1;
    }
    (idx as u16) | 0x14C0 // I2SBCK=0 (BCK mode 16*2)
}

/// AW88298 を I2S 入力・フル音量で有効化する (起動時に一度だけ呼ぶ)。
/// `i2c` は内部 I2C0 (main.rs で `board::power::init` に渡すのと同じハンドル) —
/// UI ループ (タッチ用) に move する前に済ませること。**`Speaker::new` +
/// `feed_silence` で BCK/WS を実際に流した後に呼ぶこと** (issue #102)。
/// 新 I2S ドライバは FIFO 空で BCK を止めるため `tx_enable()` だけでは
/// クロックが出ず、クロック無しで初期化するとアンプの PLL がロックしない
pub fn init_amp(i2c: &mut I2cDriver) -> Result<()> {
    aw9523_bit_on(i2c, AW9523_REG_P0_OUTPUT, AW9523_AMP_ENABLE_BIT)?;
    // ソフトリセット (fable diag, 2026-07-21): 何度もリフラッシュ/リセットを繰り返した
    // 影響でチップが変な内部状態にラッチしている可能性を排除する。0x04 の
    // AMPPD/PWDN とは別物 (esp_codec_dev / esp-bsp の aw88298 ドライバが init 冒頭で必ず実行)
    aw88298_write_reg(i2c, 0x00, 0x55AA)?;
    FreeRtos::delay_ms(5);
    aw88298_write_reg(i2c, 0x61, 0x0673)?; // boost mode disabled
    aw88298_write_reg(i2c, 0x04, 0x4040)?; // I2SEN=1 AMPPD=0 PWDN=0
    aw88298_write_reg(i2c, 0x05, 0x0008)?; // RMSE=0 HAGCE=0 HDCCE=0 HMUTE=0
    aw88298_write_reg(i2c, 0x06, reg0x06_value(SAMPLE_RATE_HZ))?;
    aw88298_write_reg(i2c, 0x0C, 0x0064)?; // volume: full
    // 診断: SYSST (reg 0x01) — PLL lock / クロック検出ビットが立っているか確認 (fable diag)
    match aw88298_read_reg(i2c, 0x01) {
        Ok(sysst) => log::info!("speaker: AW88298 SYSST(0x01)=0x{sysst:04X}"),
        Err(e) => log::warn!("speaker: AW88298 SYSST 読み出し失敗: {e:#}"),
    }
    // 診断: VDD (reg 0x12) — ADC 実測値から電圧を逆算 (datasheet: V=raw/1023*6.025V)。
    // UVLS フラグの真偽 (実際の電圧値) を直接確認する (2026-07-21)
    match aw88298_read_reg(i2c, 0x12) {
        Ok(raw) => {
            let mv = (raw as u32 & 0x3FF) * 6025 / 1023;
            log::info!("speaker: AW88298 VDD(0x12) raw=0x{raw:04X} ≒{mv}mV");
        }
        Err(e) => log::warn!("speaker: AW88298 VDD 読み出し失敗: {e:#}"),
    }
    Ok(())
}

/// SYSST (reg 0x01) を単発で読む (issue #102: PLL ロック安定性の診断用)
pub fn read_sysst(i2c: &mut I2cDriver) -> Result<u16> {
    aw88298_read_reg(i2c, 0x01)
}

/// AW88298 の全主要レジスタ (0x00-0x14, 0x60-0x61) をログへダンプする。
/// esp_codec_dev の aw88298_dump() と同じ範囲 (issue #102 診断)。
/// ビープ再生後に呼ぶと SYSST (0x01) の PLLS/CLKS を「クロック供給が十分
/// 安定した後」の値で読み直せる (init_amp 内の読み出しはリセット直後で
/// PLL ロック前の可能性があり、リフラッシュごとに値がばらついていた)。
/// Arduino (M5Unified) で音が出ている状態の同範囲ダンプと突き合わせ、
/// 差分レジスタを特定するのが目的
pub fn dump_regs(i2c: &mut I2cDriver) {
    for reg in (0x00u8..=0x14).chain(0x60..=0x61) {
        match aw88298_read_reg(i2c, reg) {
            Ok(v) => log::info!("speaker: AW88298[0x{reg:02X}]=0x{v:04X}"),
            Err(e) => log::warn!("speaker: AW88298[0x{reg:02X}] 読み出し失敗: {e:#}"),
        }
    }
}

/// 再生依頼 (issue #101/#102)。`start_player` のキュー経由で再生スレッドに渡す
pub enum Sound {
    /// 検知成功ビープ (2kHz 40ms)
    BeepOk,
    /// 「登録完了しました」音声 (~1.5 秒)
    Registered,
    /// **打刻できなかった** (3000Hz 400ms ×1)。タイムカード端末 (issue #155)。
    ///
    /// **`PunchOk` と周波数は同じ 3000Hz。区別はリズムでつける** —
    /// 「ピピッ (速く 2 回)」対「ピーッ (長く 1 回)」。
    /// **低い音にして区別してはいけない**: plan/standing-devices.md §2 の実機測定で
    /// **3000Hz が最大音量 (小型スピーカーの共振帯域)** と確定しており、
    /// 1000〜2000Hz は**同じ振幅でも聞こえが落ちる**。
    ///
    /// **なぜ要るか**: 本機は LED を持たないので、打刻しなかったときに端末が
    /// **完全に無反応**になる。実機で「2 枚見えて弾いた」のを利用者が
    /// **「壊れている」と受け取った** (2026-09-06)。**断ったことを伝える手段が要る。**
    PunchNg,
    /// 打刻成功 (3000Hz 60ms ×2、間隔 40ms)。タイムカード端末 (issue #154)。
    /// **3000Hz なのは実測** — 旧 ATOM Voice で 1000〜5000Hz を鳴らし比べ、
    /// 小型スピーカーの共振帯域である 3000Hz が最大音量だった
    /// (plan/standing-devices.md §2.1)。**この端末は LED を持たないので、
    /// これがかざした人に伝わる唯一の反応**になる (issue #151)
    PunchOk,
    /// 警告 (3000Hz 200ms ×3、間隔 200ms)。警告デバイス (issue #135)。
    ///
    /// **繰り返しはここで作らない** — 「止めるまで繰り返す」のは
    /// 呼び出し側 (alarm スレッド) が [`alc_hub_core::alarm::ALERT_PERIOD_MS`]
    /// ごとにこれを送り直すことで実現する。再生スレッドの中でループすると
    /// スレッドを長時間占有し、**ボタンで止めたのに鳴り続ける**
    /// (`rx.recv()` は再生中に次を受け取れない)。
    ///
    /// 3000Hz は実測 — 小型スピーカーの共振帯域 (plan §2)。**変えないこと**
    Alert,
    /// 警告が**解消した**合図 (1200Hz 150ms ×1)。警告デバイス (issue #135)。
    ///
    /// **ボタンで黙らせたときは鳴らさない**。ボタンなら異常は続いているので人が
    /// 見に行く必要があり、状態解消なら放置でよい。同じ音だとこの区別が現場で
    /// つかないため、警告音と高さを変えて分けている (plan §2.1)
    AlertResolved,
    /// ボタンで**黙らせているあいだ**の短い合図 (3000Hz 60ms ×1)。警告デバイス (issue #135)。
    ///
    /// [`alc_hub_core::alarm::MUTED_TICK_MS`] ごとに送られる。**完全な無音にすると
    /// 異常が続いていることを忘れられる**ため、思い出させるための最小限の合図
    /// (2026-09-09 の実機確認でのユーザー要望)。
    ///
    /// **1 発だけ**にしてあるのは [`Sound::Alert`] の 3 連と紛れないため。
    /// 3000Hz は実測 — 小型スピーカーの共振帯域 (plan §2)
    MutedTick,
    /// **沈黙** (heartbeat が来ない = USB 抜け / ブラウザを閉じた / 運行管理者タブから
    /// 離れた) で鳴動中の短い 2 連 (3000Hz 60ms ×2、間隔 40ms = [`Sound::PunchOk`] と
    /// 同じ「ピピッ」)。警告デバイス (issue #135)。
    ///
    /// [`alc_hub_core::alarm::SILENCE_TICK_MS`] ごとに送られる。「繋がっていない」の
    /// 警告は **5 秒に 1 回程度でいい**というユーザー要望 (2026-09-09) で、
    /// 着信 / NG の [`Sound::Alert`] (3 連) より弱く、[`Sound::MutedTick`] (単発) と
    /// 聞き分けられるよう 2 連にしてある。3000Hz は実測の共振帯域 (plan §2)
    SilenceTick,
    /// 「指を置いてください」(Vein Station、`VEIN SAY PLACE`)。音源は
    /// [`Sound::Registered`] と同じ作り方 (VOICEVOX:四国めたん、24kHz mono s16le)
    #[cfg(feature = "vein")]
    VeinPlace,
    /// 「もう一度置いてください」(`VEIN SAY AGAIN`)
    #[cfg(feature = "vein")]
    VeinAgain,
    /// 「読み取れませんでした」(`VEIN SAY FAILED`)。**登録完了 (`ENROLLED`) は
    /// 既存の [`Sound::Registered`] を使う**ので、ここには無い
    #[cfg(feature = "vein")]
    VeinFailed,
    /// 1 枚撮れた (モジュールの「離して」) とき: 撮れた合図のビープ ([`Sound::BeepOk`]) に続けて
    /// 「指を離してください」。登録で 4 回置くとき、離さないまま次を待たないように (ippoan/alc-app#436)
    #[cfg(feature = "vein")]
    VeinRelease,
    /// 撮れなかった (違う指だった、撮り直しの理由 `09`) とき:「指を離して、置き直してください」。端末は撮り直しを
    /// 待たずにその命令を失敗にする (2026-12-13) ので、次の命令の前に指を離してもらう
    #[cfg(feature = "vein")]
    VeinRetry,
    /// 明るさが外れて撮れなかった (撮り直しの理由 `11` = 静脈が写らない) とき:「配置を確認してください」。
    /// 置き方 (奥まで入っているか、浮いていないか) で明るさが大きく変わるため (2026-11-04 実機)。1 回の命令で多くて 1 回
    #[cfg(feature = "vein")]
    VeinCheckPlacement,
}

// 指静脈の案内音声 (`vein` feature のときだけ埋め込む — 6 本で ~510KB)。
// 作り方は play_registered と同じ: VOICEVOX:四国めたん (ノーマル、話速 0.9) を
// `outputSamplingRate=24000` / `outputStereo=false` で合成し、前後の無音
// (|s| <= 64) を切るだけ。正規化・ローパスは掛けない (README の再生成手順)
#[cfg(feature = "vein")]
const VEIN_PLACE: &[u8] = include_bytes!("../assets/vein_place_24k_s16le.raw");
#[cfg(feature = "vein")]
const VEIN_AGAIN: &[u8] = include_bytes!("../assets/vein_again_24k_s16le.raw");
#[cfg(feature = "vein")]
const VEIN_FAILED: &[u8] = include_bytes!("../assets/vein_failed_24k_s16le.raw");
#[cfg(feature = "vein")]
const VEIN_RELEASE: &[u8] = include_bytes!("../assets/vein_release_24k_s16le.raw");
#[cfg(feature = "vein")]
const VEIN_RETRY: &[u8] = include_bytes!("../assets/vein_retry_24k_s16le.raw");
#[cfg(feature = "vein")]
const VEIN_CHECK: &[u8] = include_bytes!("../assets/vein_check_24k_s16le.raw");

/// 再生専用スレッドを立て、送信ハンドルを返す (issue #102)。
/// I2S の write はブロッキングのため、NFC ポーリング等の呼び出し元スレッドで
/// 直接再生すると音声 1.5 秒ぶんポーリングが止まる (実機で反応悪化を確認)。
/// M5Unified の spk_task と同じく再生はスレッドに分離し、呼び出し側は
/// キュー投入だけで即座に戻る。再生中に届いた依頼は順次再生される
pub fn start_player(mut speaker: Speaker) -> Result<std::sync::mpsc::Sender<Sound>> {
    let (tx, rx) = std::sync::mpsc::channel::<Sound>();
    crate::task::name_next_psram(c"speaker", 8 * 1024);
    std::thread::Builder::new()
        .name("speaker".into())
        .stack_size(8 * 1024)
        .spawn(move || {
            while let Ok(sound) = rx.recv() {
                let r = match sound {
                    Sound::BeepOk => speaker.beep(2000.0, 40),
                    Sound::Registered => speaker.play_registered(),
                    Sound::PunchOk => speaker.beep_twice(3000.0, 60, 40),
                    // 長く 1 回。`beep` は終端 50ms がフェードアウトなので
                    // 「ピーッ」と減衰して終わる (成功の「ピピッ」と紛れない)
                    Sound::PunchNg => speaker.beep(3000.0, 400),
                    Sound::Alert => speaker.beep_train(3000.0, 200, 200, 3),
                    Sound::AlertResolved => speaker.beep(1200.0, 150),
                    Sound::MutedTick => speaker.beep(3000.0, 60),
                    Sound::SilenceTick => speaker.beep_train(3000.0, 60, 40, 2),
                    #[cfg(feature = "vein")]
                    Sound::VeinPlace => speaker.play_pcm_24k_mono(VEIN_PLACE),
                    #[cfg(feature = "vein")]
                    Sound::VeinAgain => speaker.play_pcm_24k_mono(VEIN_AGAIN),
                    #[cfg(feature = "vein")]
                    Sound::VeinFailed => speaker.play_pcm_24k_mono(VEIN_FAILED),
                    #[cfg(feature = "vein")]
                    Sound::VeinRelease => speaker
                        .beep(2000.0, 40)
                        .and_then(|()| speaker.play_pcm_24k_mono(VEIN_RELEASE)),
                    #[cfg(feature = "vein")]
                    Sound::VeinRetry => speaker.play_pcm_24k_mono(VEIN_RETRY),
                    #[cfg(feature = "vein")]
                    Sound::VeinCheckPlacement => speaker.play_pcm_24k_mono(VEIN_CHECK),
                };
                if let Err(e) = r {
                    log::warn!("speaker: 再生失敗: {e:#}");
                }
            }
        })?;
    Ok(tx)
}

pub struct Speaker {
    i2s: I2sDriver<'static, I2sTx>,
}

impl Speaker {
    /// I2S TX (I2S_NUM_1) を BCK=G34 / WS=G33 / DOUT=G13 で立てる。
    /// AW88298 の I2C 初期化 (`init_amp`) は別途、起動時に一度済ませておくこと
    pub fn new(
        i2s1: I2S1<'static>,
        bck: AnyIOPin<'static>,
        ws: AnyIOPin<'static>,
        dout: AnyIOPin<'static>,
    ) -> Result<Self> {
        // auto_clear=true が必須 (issue #102): 既定 false のままだと DMA が
        // アンダーラン後も最後のバッファを繰り返し送り続け、ビープが永久に
        // 止まらなくなる (M5Unified / esp-bsp とも明示的に true)
        let cfg = StdConfig::new(
            Config::default().auto_clear(true),
            StdClkConfig::from_sample_rate_hz(SAMPLE_RATE_HZ),
            StdSlotConfig::philips_slot_default(DataBitWidth::Bits16, SlotMode::Stereo),
            StdGpioConfig::default(),
        );
        let mut i2s = I2sDriver::new_std_tx(i2s1, &cfg, bck, dout, AnyIOPin::none(), ws)?;
        i2s.tx_enable()?;
        Ok(Self { i2s })
    }

    /// 無音を `duration_ms` 分流して BCK/WS を供給する (issue #102)。
    /// ESP-IDF 新 I2S ドライバは FIFO が空だと BCK を止める (TX_STOP_EN=1) ため、
    /// `tx_enable()` だけではクロックが出ない。`init_amp` の前に呼んで
    /// 「クロック供給下でアンプを初期化する」条件 (Arduino/M5Unified と同じ) を作る
    pub fn feed_silence(&mut self, duration_ms: u32) -> Result<()> {
        // black_box: 呼び出し元の定数 duration がインライン畳み込みされると
        // 特定長 (例 3840 バイト) で xtensa LLVM の ISel バグを踏む (beep 同様)
        let n_samples = core::hint::black_box((SAMPLE_RATE_HZ * duration_ms / 1000) as usize);
        let buf = vec![0u8; n_samples * 4];
        self.i2s.write_all(&buf, BLOCK)?;
        Ok(())
    }

    /// 「登録完了しました」音声を再生する (再生完了までブロック、約 1.6 秒)。
    /// 音源は VOICEVOX:四国めたん (ノーマル、話速 0.9) の 24kHz mono s16le PCM
    /// (`assets/touroku_kanryo_24k_s16le.raw`、無音トリムのみ 78KB)。
    /// 24kHz は VOICEVOX の内部ネイティブレート — エンジン側で 48kHz を要求
    /// するとリサンプルでシャリつきが乗り、ピーク正規化 (増幅) はノイズ床を
    /// 持ち上げる、のいずれも実機/PC で確認したため「無加工」で持つ (2026-07-21)。
    /// レベルは素のまま (ピーク ~12600) で音割れ閾値以下、等倍再生
    pub fn play_registered(&mut self) -> Result<()> {
        const VOICE: &[u8] = include_bytes!("../assets/touroku_kanryo_24k_s16le.raw");
        self.play_pcm_24k_mono(VOICE)
    }

    /// 24kHz mono s16le PCM を ×2 線形補間で 48kHz 化しステレオ再生する。
    /// 100ms 単位のチャンク処理で一時バッファを ~19KB に抑える (PSRAM 大確保回避)
    fn play_pcm_24k_mono(&mut self, pcm: &[u8]) -> Result<()> {
        // 200ms: PLL 再ロック + アンプ安定待ちに加え、直前のビープから
        // ワンテンポ置いてから話し始める間 (2026-07-21 実機フィードバック)
        self.feed_silence(200)?;
        const CHUNK_IN: usize = 2400; // 入力 100ms 分
        let n_in = pcm.len() / 2;
        let sample_at = |i: usize| -> i32 {
            let b = &pcm[i * 2..i * 2 + 2];
            i16::from_le_bytes([b[0], b[1]]) as i32
        };
        // 先頭 10ms (24kHz で 240 サンプル) の短いフェードイン: 立ち上がりの
        // クリック除去のみ。40ms だと立ち上がりがにじんで「ひきずる」聞こえ方に
        // なる (2026-07-21 実機)
        let fade_len = core::hint::black_box(240usize);
        let mut buf = Vec::with_capacity(CHUNK_IN * 2 * 4);
        let mut idx = 0usize;
        while idx < n_in {
            buf.clear();
            let end = (idx + CHUNK_IN).min(n_in);
            for n in idx..end {
                let s0 = sample_at(n);
                let s1 = if n + 1 < n_in { sample_at(n + 1) } else { s0 };
                for k in 0..2i32 {
                    let mut v = s0 + (s1 - s0) * k / 2;
                    if n < fade_len {
                        v = v * n as i32 / fade_len as i32;
                    }
                    let v = v as i16;
                    buf.extend_from_slice(&v.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            self.i2s.write_all(&buf, BLOCK)?;
            idx = end;
        }
        Ok(())
    }

    /// 矩形波 (簡易ビープ音) を鳴らす。呼び出し元スレッドを `duration_ms` 分ブロックする
    /// (NFC ポーリングスレッドからの呼び出し想定 — カード検知直後の1回のみなので許容)
    pub fn beep(&mut self, freq_hz: f32, duration_ms: u32) -> Result<()> {
        let n_samples = (SAMPLE_RATE_HZ * duration_ms / 1000) as usize;
        let lead_in = lead_in_samples();
        let mut buf = Vec::with_capacity((lead_in + n_samples) * 4);
        push_silence(&mut buf, lead_in);
        push_square(&mut buf, freq_hz, n_samples);
        self.i2s.write_all(&buf, BLOCK)?;
        Ok(())
    }

    /// 同じ高さのビープを間隔を空けて `count` 回鳴らす
    /// (打刻成功音 = 2 回 / 警告音 = 3 回、issue #154 / #135)。
    ///
    /// **[`Self::beep`] を複数回呼ぶのでは駄目** — 1 回ごとに先頭 20ms のリードイン
    /// 無音が入るので、間隔が `gap_ms + 20ms` に伸びて「速く 2 回」に聞こえない。
    /// リードインは先頭に 1 回だけ置き、**1 本のバッファに畳んで 1 回で書き込む**
    pub fn beep_train(
        &mut self,
        freq_hz: f32,
        on_ms: u32,
        gap_ms: u32,
        count: usize,
    ) -> Result<()> {
        // black_box: `beep` のリードインと同じ理由 — 呼び出し元の定数が畳み込まれると
        // 特定長で xtensa LLVM の "Cannot select: Constant" ISel エラーを踏む
        let n_samples = core::hint::black_box((SAMPLE_RATE_HZ * on_ms / 1000) as usize);
        let gap = core::hint::black_box((SAMPLE_RATE_HZ * gap_ms / 1000) as usize);
        let lead_in = lead_in_samples();
        let mut buf = Vec::with_capacity((lead_in + (n_samples + gap) * count) * 4);
        push_silence(&mut buf, lead_in);
        for i in 0..count {
            if i > 0 {
                push_silence(&mut buf, gap);
            }
            push_square(&mut buf, freq_hz, n_samples);
        }
        self.i2s.write_all(&buf, BLOCK)?;
        Ok(())
    }

    /// 同じ高さのビープを間隔を空けて 2 回鳴らす (打刻成功音、issue #154)。
    /// `Sound::PunchOk` は 3000Hz / 60ms / 間隔 40ms (plan §2.1 で実測確定)。
    ///
    /// [`Self::beep_train`] の `count = 2` そのもの。**生成されるバッファは
    /// 畳み込んで書いていた頃と 1 バイトも変わらない** (リードイン → 矩形波 →
    /// 無音 → 矩形波) ので、**タイムカード本番機の `PunchOk` の鳴りは不変**
    pub fn beep_twice(&mut self, freq_hz: f32, duration_ms: u32, gap_ms: u32) -> Result<()> {
        self.beep_train(freq_hz, duration_ms, gap_ms, 2)
    }
}

/// 鳴らし始めのリードイン無音の長さ (20ms)。FIFO 空で BCK が止まっていた場合の
/// コーデック PLL 再ロック時間を確保する (issue #102。ロック自体は数 ms)。
/// black_box: 定数 960 (×4=3840) が畳み込まれると xtensa LLVM の
/// "Cannot select: Constant<3840>" ISel エラーでコンパイルが落ちる
fn lead_in_samples() -> usize {
    core::hint::black_box((SAMPLE_RATE_HZ / 50) as usize)
}

/// ステレオ (L/R 同値) 16bit PCM を 1 サンプル積む
fn push_sample(buf: &mut Vec<u8>, v: i16) {
    buf.extend_from_slice(&v.to_le_bytes());
    buf.extend_from_slice(&v.to_le_bytes());
}

/// 無音を `n_samples` 分積む。
/// 注: `Vec::resize(定数長, 0)` で書くと xtensa LLVM の "Cannot select: Constant"
/// ISel エラーになるため、ループで積む
fn push_silence(buf: &mut Vec<u8>, n_samples: usize) {
    for _ in 0..n_samples {
        push_sample(buf, 0);
    }
}

/// 矩形波を `n_samples` 分積む。終端 50ms はフェードアウト (`n_samples` 以下に
/// クランプ): 矩形波をぶつ切りにするとクリックが乗る。40ms ビープでは実質全体が
/// 減衰エンベロープになり、やわらかい「ポン」という鳴りになる (実機調整)。
/// 振幅 6000 ≒ -12dB (フル音量矩形波は実機でうるさい、2026-07-21)
fn push_square(buf: &mut Vec<u8>, freq_hz: f32, n_samples: usize) {
    let half_period = ((SAMPLE_RATE_HZ as f32 / freq_hz / 2.0) as usize).max(1);
    let fade_out = core::hint::black_box((SAMPLE_RATE_HZ / 20) as usize).min(n_samples.max(1));
    for t in 0..n_samples {
        let mut v: i32 = if (t / half_period) % 2 == 0 {
            6000
        } else {
            -6000
        };
        let remain = n_samples - t;
        if remain <= fade_out {
            v = v * remain as i32 / fade_out as i32;
        }
        push_sample(buf, v as i16);
    }
}
