mod apply;
mod behavior;
mod bluetooth;
mod combo;
mod error;
mod file;
mod keymap;
mod keys;
mod local;
mod macros;
mod proto;
mod reset;
mod sensor;
mod session;
mod stdin;
#[cfg(test)]
mod tests;
mod trackball;

use std::marker::PhantomData;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use serialport::{SerialPort, SerialPortType};

use error::{Error, Kind, Result};
use session::{Port, Session};
use trackball::{Assignment, Key};

const PRODUCT: &str = "rokibo";
const RELEASE_TIME: Duration = Duration::from_secs(1);

/// Rokibo の設定を USB 経由で参照・変更します。
#[derive(Parser)]
#[command(
    name = "rokibo",
    version,
    after_help = "\
終了コード: 0 成功、1 失敗、2 引数の誤り、3 ロック中、4 他の変更と競合、5 変更の成否が不明

例:
  rokibo get
  rokibo set trackball.sensitivity=1.5 trackball.scroll_layers=6
  rokibo sensor set cpi=1200
  rokibo display set auto_off_seconds=30
  rokibo touchpad set scroll_scale_percent=300
  rokibo keymap set 0 30=key:ESC
  rokibo behavior list
  rokibo behavior add tap-dance:0 name=Esc/Caps bindings=key:ESC,key:CAPS
  rokibo combo add 0 name=Esc positions=0,1 binding=key:ESC
  rokibo macro add 0 name=挨拶 text:Hello tap:key:ENTER
  rokibo bluetooth select 0
  rokibo export > rokibo.txt
  rokibo apply --dry-run rokibo.txt
  rokibo reset --yes"
)]
struct Cli {
    /// シリアルポート。省略すると接続中の Rokibo を探します
    #[arg(long, global = true)]
    port: Option<String>,
    /// JSON で出力します
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 接続先と対応機能を表示します
    Info,
    /// 設定を KEY=VALUE の形で表示します。ロック中でも使えます
    Get {
        /// 表示する設定。省略するとすべて表示します
        #[arg(value_name = "KEY")]
        keys: Vec<Key>,
    },
    /// 設定を変更して保存します。1つでも失敗したら、どれも変更しません
    Set(SetArgs),
    /// ボールのセンサー（CPI、省電力）を参照・変更します。ロックの解除が必要です
    #[command(subcommand)]
    Sensor(SensorCommand),
    /// IPS 付きドングルの画面の設定を参照・変更します。参照はロック中でも使えます
    #[command(subcommand)]
    Display(DisplayCommand),
    /// ボールで行うスクロール、ズーム、スワイプの設定を参照・変更します。参照はロック中でも使えます
    #[command(subcommand)]
    Touchpad(TouchpadCommand),
    /// キーの割り当てとレイヤー名を参照・変更します。ロックの解除が必要です
    #[command(subcommand)]
    Keymap(KeymapCommand),
    /// キー動作（Hold-Tap、Tap Dance、Mod-Morph）を参照・変更します。ロックの解除が必要です
    #[command(subcommand)]
    Behavior(BehaviorCommand),
    /// コンボ（複数のキーの同時押し）を参照・変更します。ロックの解除が必要です
    #[command(subcommand)]
    Combo(ComboCommand),
    /// マクロ（登録した順のキー入力）を参照・変更します。一覧はロック中でも使えます
    #[command(subcommand)]
    Macro(MacroCommand),
    /// Bluetooth のプロファイルと、入力の出力優先順位を参照・変更します。参照はロック中でも使えます
    #[command(subcommand)]
    Bluetooth(BluetoothCommand),
    /// 設定をファイルの形式で標準出力に書きます。apply で読み込めます
    ///
    /// Bluetooth の設定は含みません。マクロの内容は平文で書きます。
    Export {
        /// 書き出す種類。省略するとすべて書き出します
        #[arg(value_name = "KIND")]
        kinds: Vec<file::Kind>,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// ファイルの設定のうち、現在の値と違うものだけを保存します。ロックの解除が必要です
    #[command(after_help = APPLY_HELP)]
    Apply(ApplyArgs),
    /// すべての設定を初期値に戻します。元に戻せません。ロックの解除が必要です
    ///
    /// キーマップ、キー動作、コンボ、マクロ、トラックボール、センサー、ディスプレイ、タッチパッドの設定と、ほかのアプリの保存していない変更を消します。
    ///
    /// Bluetooth のペアリングと名前は残ります。
    ///
    /// ドングルから実行するときは、右側の電源を入れておきます。
    Reset {
        /// 初期化を実行します。付けなければ、何も変更せずに終わります
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        unlock: Unlock,
    },
}

impl Command {
    /// The settings in which `-` stands for the standard input, and the names of those that take
    /// one value, or `None` if all do.
    fn expandable(&mut self) -> Option<(&mut Vec<String>, Option<&'static [&'static str]>)> {
        match self {
            Command::Macro(MacroCommand::Add(args) | MacroCommand::Set(args)) => {
                Some((&mut args.settings, Some(&["name"])))
            }
            Command::Set(SetArgs { settings, .. })
            | Command::Sensor(SensorCommand::Set { settings, .. })
            | Command::Display(DisplayCommand::Set(LocalSetArgs { settings, .. }))
            | Command::Touchpad(TouchpadCommand::Set(LocalSetArgs { settings, .. }))
            | Command::Keymap(KeymapCommand::Set { settings, .. })
            | Command::Behavior(
                BehaviorCommand::Add(BehaviorArgs { settings, .. })
                | BehaviorCommand::Set(BehaviorArgs { settings, .. }),
            )
            | Command::Combo(
                ComboCommand::Add(ComboArgs { settings, .. })
                | ComboCommand::Set(ComboArgs { settings, .. })
                | ComboCommand::Defaults(ComboDefaultsCommand::Set { settings, .. }),
            )
            | Command::Macro(MacroCommand::Defaults(MacroDefaultsCommand::Set {
                settings, ..
            })) => Some((settings, None)),
            _ => None,
        }
    }
}

const APPLY_HELP: &str = "\
ファイルの形式は、見出しと、その下に並べた get の出力です。export で作れます。
  # コメント
  [combo 0]
  name=Esc
  positions=0,1
  binding=key:ESC
  [keymap 0]
  name=Base
  30=key:ESC
  [unused]
  combo=1,2

見出し:
  [macro 番号] [macro defaults] [behavior 対象] [combo 番号] [combo defaults]
  [keymap レイヤー] [trackball] [display] [touchpad] [sensor] [unused]
書かなかった見出しと設定は変更しません。[unused] に書いた番号の、マクロ（macro）、コンボ（combo）、
Tap Dance（tap-dance）、Mod-Morph（mod-morph）は削除します。同じ番号の見出しがあれば、見出しを優先します。

保存を始める前にファイル全体を検証し、誤りがあれば何も変更しません。ただし、センサー、ディスプレイ、
タッチパッドの値の範囲は、保存するときにキーボードが確かめます。
保存は1件ずつ行います。途中で失敗するとそこで止まり、保存済みの設定は元に戻しません。
1件以上を保存した後に失敗したときは、終了コード5で終わります。

例:
  rokibo export > rokibo.txt
  rokibo apply --dry-run rokibo.txt
  rokibo apply rokibo.txt";

#[derive(Args)]
struct ApplyArgs {
    /// 読み込むファイル。- は標準入力を表します
    #[arg(value_name = "FILE")]
    file: String,
    /// 検証と差分の表示だけを行います。何も変更しません
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    unlock: Unlock,
    /// ファイルに書かれた対象に保存していない変更が残っていたら、破棄してから変更します。
    /// 同じ種類の、ファイルにない対象の未保存の変更も破棄します
    #[arg(long)]
    discard_unsaved: bool,
}

const KEYMAP_HELP: &str = "\
LAYER はレイヤーの番号で、0から始まります。keymap list で確認できます。

設定:
  <位置>=<動作>   30=key:ESC のように、キーの位置と動作を指定します
  -               その位置に、標準入力の各行を書いたものとして読みます。引用符は要りません。
                  同じ位置が引数にもあれば、引数を使います
位置（Studio の表示より1小さい値です）:
   0  1  2  3  4          5  6  7  8  9
  10 11 12 13 14         15 16 17 18 19
  20 21 22 23 24         25 26 27 28 29
  30 31 32 33 34 35   36 37       38 39
動作:
  key:ESC、key:LSHFT+N2         キー入力。ZMK のキー名で指定します
  \"Momentary Layer:1\"         動作名と引数。引数は : で区切ります
  \"Layer-Tap:2:BSPC\"、\"Mouse Key Press:MB1\"、\"Runtime Macro:0\"、Transparent など

例:
  rokibo keymap set 0 30=key:ESC 33=\"Layer-Tap:2:BSPC\"
  rokibo keymap get 0 > base.txt
  rokibo keymap set 0 - < base.txt";

#[derive(Subcommand)]
enum KeymapCommand {
    /// レイヤーを、優先順位の低い順に一覧にします
    List {
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 1レイヤーの割り当てを 位置=動作 の形で表示します
    #[command(after_help = KEYMAP_HELP)]
    Get {
        #[arg(value_name = "LAYER")]
        layer: u32,
        /// 表示するキーの位置。省略するとすべて表示します
        #[arg(value_name = "POSITION")]
        positions: Vec<u32>,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 1レイヤーの割り当てを変更して保存します
    ///
    /// 保存の途中で失敗すると、一部のキーだけが変わることがあります。その場合は変わったキーを表示します。
    #[command(after_help = KEYMAP_HELP)]
    Set {
        #[arg(value_name = "LAYER")]
        layer: u32,
        #[arg(value_name = "POSITION=BINDING", required = true)]
        settings: Vec<String>,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardKeymap,
    },
    /// レイヤーの名前を変更して保存します
    Rename {
        #[arg(value_name = "LAYER")]
        layer: u32,
        /// UTF-8 で19バイト以内の名前
        #[arg(value_name = "NAME")]
        name: String,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardKeymap,
    },
}

#[derive(Args)]
struct DiscardKeymap {
    /// 保存していない変更が残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた、全レイヤーの割り当て、レイヤーの順序、物理配列が対象です
    #[arg(long)]
    discard_unsaved: bool,
}

const BLUETOOTH_HELP: &str = "\
PROFILE はプロファイルの番号で、0から始まります。キーマップの BT_SEL と同じ番号です。bluetooth list で確認できます。";

#[derive(Subcommand)]
enum BluetoothCommand {
    /// プロファイルを一覧にします。* は選択中を表します
    List,
    /// プロファイルを切り替えます
    ///
    /// 機器が接続されていないプロファイルに切り替えると、キーボードが自動でロックします。
    #[command(after_help = BLUETOOTH_HELP)]
    Select {
        #[arg(value_name = "PROFILE")]
        profile: u32,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// ペアリング済みのプロファイルに名前を付けます
    #[command(after_help = BLUETOOTH_HELP)]
    Rename {
        #[arg(value_name = "PROFILE")]
        profile: u32,
        /// UTF-8 で31バイト以内の名前。空文字列 "" を指定すると名前を消します
        #[arg(value_name = "NAME")]
        name: String,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// ペアリングを解除します。元に戻すには、機器側の登録も消してペアリングし直します
    #[command(after_help = BLUETOOTH_HELP)]
    Unpair {
        #[arg(value_name = "PROFILE")]
        profile: u32,
        /// 解除を実行します。付けなければ、相手を表示するだけで終わります
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// USB と Bluetooth の両方につながっているときの入力先を、表示または変更します
    ///
    /// ble に変えると、USB では通信できなくなることがあります。ドングルは、USB を挿し直すと usb に戻ります。
    Output {
        /// 優先する入力先。省略すると現在の値を表示します
        #[arg(value_name = "OUTPUT")]
        output: Option<bluetooth::Output>,
        #[command(flatten)]
        unlock: Unlock,
    },
}

#[derive(Args)]
struct Unlock {
    /// ロックの解除を待ちます。秒数を省略すると60秒待ちます
    #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "60", require_equals = true)]
    wait_unlock: Option<u64>,
}

#[derive(Subcommand)]
enum SensorCommand {
    /// 設定を KEY=VALUE の形で表示します
    Get {
        /// 表示する設定。省略するとすべて表示します
        #[arg(value_name = "KEY")]
        keys: Vec<sensor::Key>,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = SENSOR_HELP)]
    Set {
        #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<sensor::Assignment>)]
        settings: Vec<String>,
        #[command(flatten)]
        unlock: Unlock,
        /// 保存していない変更が残っていたら、破棄してから変更します。
        /// ほかのアプリで変えた、センサーの全設定が対象です
        #[arg(long)]
        discard_unsaved: bool,
    },
}

#[derive(Args)]
struct LocalSetArgs<S: local::Settings> {
    #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<local::Assignment<S>>)]
    settings: Vec<String>,
    #[command(flatten)]
    unlock: Unlock,
    /// 保存していない変更が残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた、同じ画面の全設定が対象です
    #[arg(long)]
    discard_unsaved: bool,
    #[arg(skip)]
    kind: PhantomData<S>,
}

#[derive(Subcommand)]
enum DisplayCommand {
    /// 設定を KEY=VALUE の形で表示します
    Get {
        /// 表示する設定。省略するとすべて表示します
        #[arg(value_name = "KEY")]
        keys: Vec<local::Key<proto::display::Settings>>,
    },
    /// 設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = DISPLAY_HELP)]
    Set(LocalSetArgs<proto::display::Settings>),
}

#[derive(Subcommand)]
enum TouchpadCommand {
    /// 設定を KEY=VALUE の形で表示します
    Get {
        /// 表示する設定。省略するとすべて表示します
        #[arg(value_name = "KEY")]
        keys: Vec<local::Key<proto::virtual_touchpad::Settings>>,
    },
    /// 設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = TOUCHPAD_HELP)]
    Set(LocalSetArgs<proto::virtual_touchpad::Settings>),
}

const DISPLAY_HELP: &str = "\
設定:
  auto_off_seconds  操作がないときに消灯するまでの秒数。0〜86400、0で消灯しない
  logo_ms           起動時にロゴを表示する時間（ミリ秒）。0〜60000。次の起動から反映します
  battery_low       電池残量を黄で表示する下限（%）。1〜100
  battery_good      電池残量を緑で表示する下限（%）。battery_low〜100
  layout_us         キー表示を US 配列にする。false は JIS 配列。本体の KEY1 でも変わります

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。

例:
  rokibo display get > display.txt
  rokibo display set - < display.txt";

const TOUCHPAD_HELP: &str = "\
感度と向き:
  scroll_scale_percent  スクロールの感度（%）。1〜10000
  swipe_scale_percent   スワイプの感度（%）。1〜10000
  zoom_counts           ズームに必要なボールの移動量。50〜20000、小さいほど速い
  invert_x、invert_y、invert_zoom
                        左右、上下、ズームの向きを反転する。true または false
触れ始めと離した後:
  start_threshold       動き始めのしきい値（0.01 mm）。0〜10000
  min_contact_ms        最短の接触時間。0〜10000
  settle_ms             離した後に静止を待つ時間。0〜10000
  settle_max_ms         静止を待つ時間の上限。0〜60000
慣性:
  coast_speed           慣性が始まる速さ（mm/s）。0〜2000
  coast_drop_percent    減速とみなす割合（%）。0〜100
  coast_boost_percent   慣性の強さ（%）。0〜1000
  coast_stop            ボールの揺れを無視する範囲（0.01 mm）。0〜10000
  coast_ms              慣性スクロールを止めるまでの時間。0〜60000、0でパソコンに任せる
  inertia_ms            慣性が続くとみなす時間。0〜60000
_ms の単位はミリ秒です。変更は次のタッチパッド操作から反映します。

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。

例:
  rokibo touchpad get > touchpad.txt
  rokibo touchpad set - < touchpad.txt";

const SENSOR_HELP: &str = "\
設定:
  cpi                     解像度。200〜3200、200刻み
  report_interval_min_ms  動きを送る最短の間隔。0〜1000
  force_awake             省電力に移らない。true または false
ボールが止まると、確認の間隔を REST1、REST2、REST3 の順に延ばします。
  run_downshift_ms        REST1 に移るまでの時間。32〜8160
  rest1_downshift_ms      REST2 に移るまでの時間。rest1_sample_ms の16〜4080倍
  rest2_downshift_ms      REST3 に移るまでの時間。rest2_sample_ms の128〜32640倍
  rest1_sample_ms、rest2_sample_ms、rest3_sample_ms
                          それぞれの確認の間隔。10〜2550、10刻み
時間の単位はミリ秒です。移るまでの時間は、初期の確認の間隔から計算した範囲にも収める必要があります。

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。

例:
  rokibo sensor get > sensor.txt
  rokibo sensor set - < sensor.txt";

const TARGET_HELP: &str = "\
対象:
  tap-dance:0、mod-morph:0  種類と定義番号
  \"Mod-Tap\"                 Hold-Tap は名前。behavior list で確認できます";

const BEHAVIOR_HELP: &str = "\
対象:
  tap-dance:0、mod-morph:0  種類と定義番号
  \"Mod-Tap\"                 Hold-Tap は名前。behavior list で確認できます

共通の設定:
  name                         表示名。空にすると既定の名前に戻ります
Tap Dance:
  tapping_term_ms              次のタップを待つ時間（ミリ秒）
  bindings                     1回、2回…と押したときの動作。key:ESC,key:CAPS のように並べます
Mod-Morph:
  normal、morph                通常の動作と、修飾キーを押しているときの動作
  mods                         切り替える修飾キー。LSHFT,RSHFT または none
  keep_mods                    切り替え後も送る修飾キー。指定方法は mods と同じです
Hold-Tap:
  tapping_term_ms              長押しと判定するまでの時間（ミリ秒）
  quick_tap_ms                 タップ直後の長押しをタップの連打にする時間。none で無効
  require_prior_idle_ms        直前の入力からこの時間内はタップにする。none で無効
  flavor                       hold-preferred、balanced、tap-preferred、tap-unless-interrupted
  hold_while_undecided、hold_while_undecided_linger、retro_tap、hold_trigger_on_release
                               true または false
  hold、tap                    長押しとタップの動作名。引数はキーマップで指定します

動作:
  key:ESC、key:LSHFT+N2        キー入力。ZMK のキー名で指定します
  \"Momentary Layer:1\"        動作名と引数。引数は : で区切ります

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。

例:
  rokibo behavior set \"Mod-Tap\" tapping_term_ms=180
  rokibo behavior get tap-dance:0 | rokibo behavior add tap-dance:1 - name=写し";

const COMBO_HELP: &str = "\
SLOT はコンボの番号で、0から始まります。combo list で確認できます。

設定:
  name                   表示名
  positions              同時に押すキーの位置。0,1 のように2〜16個。左上のキーが0で、Studio の表示より1小さい値です
  binding                発動時の動作。key:ESC、\"Momentary Layer:1\"、\"Runtime Tap Dance:0\" など
  layers                 発動するレイヤーの番号。1,2 または all
  enabled                true または false
  timeout_ms             最初のキーから全部押すまでの制限時間。0で共通設定に従う
  require_prior_idle_ms  直前の入力からこの時間内は発動しない。0で共通設定に従う
  slow_release           最後のキーを離すまで動作を続ける。true、false または default（共通設定に従う）
add では positions と binding が必要です。時間の単位はミリ秒です。

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。

例:
  rokibo combo add 0 name=Esc positions=0,1 binding=key:ESC
  rokibo combo get 0 | rokibo combo add 1 - positions=2,3";

const COMBO_DEFAULTS_HELP: &str = "\
設定:
  timeout_ms             最初のキーから全部押すまでの制限時間。1〜65535
  slow_release           最後のキーを離すまで動作を続ける。true または false
  require_prior_idle_ms  直前の入力からこの時間内は発動しない。0〜65535、0で無効
時間の単位はミリ秒です。

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。";

#[derive(Subcommand)]
enum ComboCommand {
    /// 登録済みのコンボを一覧にします
    List {
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 1件の設定を KEY=VALUE の形で表示します
    Get {
        #[arg(value_name = "SLOT")]
        slot: u32,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 空いている番号にコンボを作ります
    #[command(after_help = COMBO_HELP)]
    Add(ComboArgs),
    /// 1件の設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = COMBO_HELP)]
    Set(ComboArgs),
    /// コンボを削除します。止めるだけなら set で enabled=false にします
    Delete {
        #[arg(value_name = "SLOT")]
        slot: u32,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardCombos,
    },
    /// 共通設定を参照・変更します。参照はロック中でも使えます
    #[command(subcommand)]
    Defaults(ComboDefaultsCommand),
}

#[derive(Subcommand)]
enum ComboDefaultsCommand {
    /// 設定を KEY=VALUE の形で表示します
    Get,
    /// 設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = COMBO_DEFAULTS_HELP)]
    Set {
        #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<behavior::Assignment>)]
        settings: Vec<String>,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardCombos,
    },
}

#[derive(Args)]
struct DiscardCombos {
    /// 対象に保存していない変更が残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた、すべてのコンボと共通設定の未保存の変更が対象です
    #[arg(long)]
    discard_unsaved: bool,
}

#[derive(Args)]
struct ComboArgs {
    #[arg(value_name = "SLOT")]
    slot: u32,
    #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<behavior::Assignment>)]
    settings: Vec<String>,
    #[command(flatten)]
    unlock: Unlock,
    #[command(flatten)]
    discard: DiscardCombos,
}

const MACRO_HELP: &str = "\
SLOT はマクロの番号で、0から始まります。キーマップとコンボの Runtime Macro は、この番号でマクロを選びます。

設定:
  name=<名前>       表示名。UTF-8 で24バイトまで
  step=<手順>       手順。step= は省略できます。書いた順に実行します
  -                 その位置に、標準入力の各行を書いたものとして読みます。引用符は要りません。
                    name が引数にもあれば引数を使い、手順は書いた順につなげます
手順:
  tap:<動作>        押して離す。key:ENTER、key:LCTRL+C、\"Momentary Layer:1\" など
  press:<動作>      押したままにする
  release:<動作>    離す
  delay:<ミリ秒>    待つ
  text:<文字>       文字を入力する。英数字と記号、空白
  keys:<キー>,...   キーを順に打つ。A、LSHFT+N1、ENTER など
add では name と手順が必要です。set で手順を1つでも書くと、手順全体を置き換えます。
手順は64個までで、text と keys は1文字を1個と数えます。
text が送るのは US 配列のキーです。パソコンが JIS 配列だと、入力される記号が変わります。

例:
  rokibo macro add 0 name=挨拶 \"text:Hello, world\" delay:100 tap:key:ENTER
  rokibo macro set 0 - < macro.txt
  rokibo macro get 0 | rokibo macro add 1 name=写し -
  rokibo macro get 0 | rokibo macro set 0 - tap:key:ENTER";

const MACRO_DEFAULTS_HELP: &str = "\
設定:
  tap_ms  tap、text、keys でキーを押しておく時間（ミリ秒）。0〜10000

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。";

#[derive(Subcommand)]
enum MacroCommand {
    /// 登録済みのマクロの名前と大きさを一覧にします。ロック中でも使えます
    List,
    /// 1件の内容を表示します。1行が add と set の引数1つです
    Get {
        #[arg(value_name = "SLOT")]
        slot: u32,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 空いている番号にマクロを作ります
    #[command(after_help = MACRO_HELP)]
    Add(MacroArgs),
    /// 1件の内容を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = MACRO_HELP)]
    Set(MacroArgs),
    /// マクロを削除します
    Delete {
        #[arg(value_name = "SLOT")]
        slot: u32,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardMacros,
    },
    /// 共通設定を参照・変更します。参照はロック中でも使えます
    #[command(subcommand)]
    Defaults(MacroDefaultsCommand),
}

#[derive(Subcommand)]
enum MacroDefaultsCommand {
    /// 設定を KEY=VALUE の形で表示します
    Get,
    /// 設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = MACRO_DEFAULTS_HELP)]
    Set {
        #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<behavior::Assignment>)]
        settings: Vec<String>,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardMacros,
    },
}

#[derive(Args)]
struct DiscardMacros {
    /// 対象に保存していない変更が残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた、すべてのマクロと共通設定の未保存の変更が対象です
    #[arg(long)]
    discard_unsaved: bool,
}

#[derive(Args)]
struct MacroArgs {
    #[arg(value_name = "SLOT")]
    slot: u32,
    #[arg(value_name = "SETTING", required = true)]
    settings: Vec<String>,
    #[command(flatten)]
    unlock: Unlock,
    #[command(flatten)]
    discard: DiscardMacros,
}

#[derive(Subcommand)]
enum BehaviorCommand {
    /// Hold-Tap と、定義済みの Tap Dance、Mod-Morph を一覧にします
    List {
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 1件の設定を KEY=VALUE の形で表示します
    #[command(after_help = TARGET_HELP)]
    Get {
        #[arg(value_name = "TARGET")]
        target: behavior::Target,
        #[command(flatten)]
        unlock: Unlock,
    },
    /// 1件の設定を変更して保存します。失敗したら、何も変更しません
    #[command(after_help = BEHAVIOR_HELP)]
    Set(BehaviorArgs),
    /// 空いている番号に Tap Dance または Mod-Morph を作ります
    ///
    /// 削除した番号がキーマップに残っていると、そのキーが新しい定義で動きます。
    #[command(after_help = BEHAVIOR_HELP)]
    Add(BehaviorArgs),
    /// Tap Dance と Mod-Morph は定義を削除し、Hold-Tap は初期設定に戻します
    #[command(after_help = TARGET_HELP)]
    Reset {
        #[arg(value_name = "TARGET")]
        target: behavior::Target,
        #[command(flatten)]
        unlock: Unlock,
        #[command(flatten)]
        discard: DiscardBehaviors,
    },
}

#[derive(Args)]
struct DiscardBehaviors {
    /// 対象に保存していない変更が残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた、すべてのキー動作の未保存の変更が対象です
    #[arg(long)]
    discard_unsaved: bool,
}

#[derive(Args)]
struct BehaviorArgs {
    #[arg(value_name = "TARGET")]
    target: behavior::Target,
    #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<behavior::Assignment>)]
    settings: Vec<String>,
    #[command(flatten)]
    unlock: Unlock,
    #[command(flatten)]
    discard: DiscardBehaviors,
}

#[derive(Args)]
#[command(after_help = "\
設定:
  trackball.sensitivity    カーソル感度。1.5 や 3/2 のように指定します
  trackball.scroll_scale   スクロール倍率。指定方法は感度と同じです
  trackball.scroll_layers  ボールでスクロールするレイヤーの番号。5,6 または none

- を書くと、標準入力の各行を、引用符なしでその位置に書いたものとして読みます。同じ設定が引数にもあれば、引数を使います。

例:
  rokibo get > trackball.txt
  rokibo set - < trackball.txt")]
struct SetArgs {
    #[arg(value_name = "KEY=VALUE", required = true, value_parser = stdin::check::<Assignment>)]
    settings: Vec<String>,
    #[command(flatten)]
    unlock: Unlock,
    /// 保存していない変更が機器に残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた回転や慣性など、ボールの全設定が対象です
    #[arg(long)]
    discard_unsaved: bool,
}

fn main() -> ExitCode {
    match run(&mut Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("エラー: {error}");
            ExitCode::from(error.kind.exit_code())
        }
    }
}

fn run(cli: &mut Cli) -> Result<()> {
    // Read all of it before opening the port, which the command on the other side of a pipe may
    // be using.
    if let Some((settings, single)) = cli.command.expandable() {
        stdin::expand(settings, single, std::io::stdin())?;
    }
    let sections = match &cli.command {
        Command::Apply(args) => file::read(&args.file, std::io::stdin())?,
        Command::Export { .. } if cli.json => {
            return Err(Error::usage("export では --json を使えません。"));
        }
        _ => Vec::new(),
    };
    let path = match &cli.port {
        Some(path) => path.clone(),
        None => find_port()?,
    };
    let mut session = Session::open(open_port(&path)?)?;
    match &cli.command {
        Command::Info => info(&mut session, &path, cli.json),
        Command::Get { keys } => get(&mut session, keys, cli.json),
        Command::Set(args) => set(&mut session, args, cli.json),
        Command::Sensor(command) => sensor(&mut session, command, cli.json),
        Command::Display(DisplayCommand::Get { keys }) => local_get(&mut session, keys, cli.json),
        Command::Display(DisplayCommand::Set(args)) => local_set(&mut session, args, cli.json),
        Command::Touchpad(TouchpadCommand::Get { keys }) => local_get(&mut session, keys, cli.json),
        Command::Touchpad(TouchpadCommand::Set(args)) => local_set(&mut session, args, cli.json),
        Command::Keymap(command) => keymap(&mut session, command, cli.json),
        Command::Behavior(command) => behavior(&mut session, command, cli.json),
        Command::Combo(command) => combo(&mut session, command, cli.json),
        Command::Macro(command) => macros(&mut session, command, cli.json),
        Command::Bluetooth(command) => bluetooth(&mut session, command, cli.json),
        Command::Export { kinds, unlock } => export(&mut session, kinds, unlock),
        Command::Apply(args) => apply(&mut session, &sections, args, cli.json),
        Command::Reset { yes, unlock } => reset(&mut session, *yes, unlock),
    }
}

fn export<P: Port>(session: &mut Session<P>, kinds: &[file::Kind], unlock: &Unlock) -> Result<()> {
    use file::Kind::{Display, Touchpad, Trackball};
    let readable = |kind: &file::Kind| matches!(kind, Trackball | Display | Touchpad);
    if kinds.is_empty() || !kinds.iter().all(readable) {
        require_unlock(session, unlock)?;
    }
    print!("{}", file::export(session, kinds)?);
    Ok(())
}

fn apply<P: Port>(
    session: &mut Session<P>,
    sections: &[file::Section],
    args: &ApplyArgs,
    json: bool,
) -> Result<()> {
    if args.dry_run {
        require_unlock(session, &args.unlock)?;
    } else {
        unlock_and_release(session, &args.unlock)?;
    }
    let options = apply::Options {
        dry_run: args.dry_run,
        discard_unsaved: args.discard_unsaved,
        json,
    };
    apply::run(session, sections, &options)
}

fn find_port() -> Result<String> {
    let ports = serialport::available_ports()
        .map_err(|error| Error::failed(format!("シリアルポートを調べられませんでした: {error}")))?;
    let mut found: Vec<_> = ports
        .into_iter()
        .filter(|port| match &port.port_type {
            SerialPortType::UsbPort(usb) => usb.product.as_deref() == Some(PRODUCT),
            _ => false,
        })
        // macOS lists each device twice.
        .filter(|port| !port.port_name.starts_with("/dev/tty."))
        .map(|port| port.port_name)
        .collect();
    match found.len() {
        0 => Err(Error::failed(
            "Rokibo が見つかりません。右側またはドングルを USB で接続してください。",
        )),
        1 => Ok(found.remove(0)),
        _ => Err(Error::usage(format!(
            "Rokibo が複数あります。--port で選んでください: {}",
            found.join("、")
        ))),
    }
}

fn open_port(path: &str) -> Result<Box<dyn SerialPort>> {
    serialport::new(path, 115_200)
        .timeout(Duration::from_millis(50))
        .open()
        .map_err(|error| match error.kind {
            serialport::ErrorKind::Io(std::io::ErrorKind::NotFound) => {
                Error::failed(format!("{path} が見つかりません。"))
            }
            _ => Error::failed(format!(
                "{path} を開けませんでした。Studio など、ほかのアプリで接続中なら切断してください: {error}"
            )),
        })
}

fn info<P: Port>(session: &mut Session<P>, path: &str, json: bool) -> Result<()> {
    let name = session.device_name()?;
    let locked = session.locked()?;
    let api = if session.has(trackball::SUBSYSTEM) {
        Some(trackball::get(session)?.api_version)
    } else {
        None
    };
    let behaviors_api = if session.has(behavior::SUBSYSTEM) {
        Some(behavior::list(session)?.api_version)
    } else {
        None
    };
    let combos_api = if session.has(combo::SUBSYSTEM) {
        Some(combo::defaults(session)?.api_version)
    } else {
        None
    };
    let macros_api = if session.has(macros::SUBSYSTEM) {
        Some(macros::defaults(session)?.api_version)
    } else {
        None
    };
    let display_api = local_api::<proto::display::Settings, P>(session)?;
    let touchpad_api = local_api::<proto::virtual_touchpad::Settings, P>(session)?;
    if json {
        print_json(&serde_json::json!({
            "port": path,
            "name": name,
            "locked": locked,
            "trackball_api_version": api,
            "behaviors_api_version": behaviors_api,
            "combos_api_version": combos_api,
            "macros_api_version": macros_api,
            "display_api_version": display_api,
            "touchpad_api_version": touchpad_api,
            "subsystems": session.subsystems(),
        }));
        return Ok(());
    }
    println!("ポート: {path}");
    println!("名前: {name}");
    println!(
        "ロック: {}",
        if locked {
            "ロック中"
        } else {
            "解除済み"
        }
    );
    let support = |api| match api {
        None => "非対応".to_owned(),
        Some(0) => "参照のみ（変更にはファームウェアの更新が必要）".to_owned(),
        Some(version) => format!("参照と変更（API {version}）"),
    };
    println!("トラックボール: {}", support(api));
    println!("キー動作: {}", support(behaviors_api));
    let local_support = |api| match api {
        Some(0) => "ファームウェアの更新が必要".to_owned(),
        api => support(api),
    };
    println!("コンボ: {}", local_support(combos_api));
    println!("マクロ: {}", local_support(macros_api));
    println!("ディスプレイ: {}", local_support(display_api));
    println!("タッチパッド: {}", local_support(touchpad_api));
    println!("サブシステム: {}", session.subsystems().join(", "));
    Ok(())
}

fn get<P: Port>(session: &mut Session<P>, keys: &[Key], json: bool) -> Result<()> {
    let info = trackball::get(session)?;
    if let Some(key) = keys
        .iter()
        .find(|key| trackball::value(&info, **key).is_none())
    {
        return Err(Error::failed(format!(
            "このファームウェアは {} に対応していません。",
            key.name()
        )));
    }
    print_settings(&info, if keys.is_empty() { &Key::ALL } else { keys }, json);
    if keys.is_empty()
        && Key::ALL
            .iter()
            .any(|key| trackball::value(&info, *key).is_none())
    {
        eprintln!("注意: このファームウェアが返さない設定は省きました。");
    }
    if info.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
    Ok(())
}

fn set<P: Port>(session: &mut Session<P>, args: &SetArgs, json: bool) -> Result<()> {
    let assignments: Vec<Assignment> = stdin::parse(&args.settings)?;
    // Report mistakes before asking the user to unlock.
    trackball::check(&trackball::get(session)?, &assignments)?;
    wait_unlock(session, &args.unlock)?;
    let mut info = trackball::get(session)?;
    if info.unsaved && args.discard_unsaved {
        info = trackball::discard(session)?;
        eprintln!("保存していない変更を破棄しました。");
    }
    let info = trackball::set(session, &info, &assignments)?;
    let keys: Vec<_> = assignments.iter().map(Assignment::key).collect();
    print_settings(&info, &keys, json);
    Ok(())
}

fn sensor<P: Port>(session: &mut Session<P>, command: &SensorCommand, json: bool) -> Result<()> {
    let (state, keys) = match command {
        SensorCommand::Get { keys, unlock } => {
            require_unlock(session, unlock)?;
            let state = sensor::Sensor::find(session)?.get(session)?;
            let all = keys.is_empty().then(|| sensor::Key::ALL.to_vec());
            (state, all.unwrap_or_else(|| keys.clone()))
        }
        SensorCommand::Set {
            settings,
            unlock,
            discard_unsaved,
        } => {
            let assignments: Vec<_> = stdin::parse(settings)?;
            sensor::check(&assignments)?;
            require_unlock(session, unlock)?;
            let sensor = sensor::Sensor::find(session)?;
            let state = sensor.set(session, &assignments, *discard_unsaved)?;
            (
                state,
                assignments.iter().map(sensor::Assignment::key).collect(),
            )
        }
    };
    if json {
        print_json(&sensor::to_json(&state, &keys));
    } else {
        print!("{}", sensor::to_text(&state, &keys));
    }
    if state.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
    Ok(())
}

fn local_get<S: local::Settings, P: Port>(
    session: &mut Session<P>,
    keys: &[local::Key<S>],
    json: bool,
) -> Result<()> {
    let state = local::get(session)?;
    if keys.is_empty() {
        print_local(&state, &local::Key::all(), json);
    } else {
        print_local(&state, keys, json);
    }
    Ok(())
}

fn local_set<S: local::Settings, P: Port>(
    session: &mut Session<P>,
    args: &LocalSetArgs<S>,
    json: bool,
) -> Result<()> {
    let assignments: Vec<local::Assignment<S>> = stdin::parse(&args.settings)?;
    local::check(&assignments)?;
    require_unlock(session, &args.unlock)?;
    let state = local::set(session, &assignments, args.discard_unsaved)?;
    let keys: Vec<_> = assignments.iter().map(|a| a.key.clone()).collect();
    print_local(&state, &keys, json);
    Ok(())
}

fn print_local<S: local::Settings>(state: &local::State<S>, keys: &[local::Key<S>], json: bool) {
    if json {
        print_json(&local::to_json(state, keys));
    } else {
        print!("{}", local::to_text(state, keys));
    }
    if state.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
}

/// The API version, 0 if the firmware is too old, or `None` without these settings.
fn local_api<S: local::Settings, P: Port>(session: &mut Session<P>) -> Result<Option<u32>> {
    if !session.has(S::SUBSYSTEM) {
        return Ok(None);
    }
    match local::get::<S, P>(session) {
        Ok(state) => Ok(Some(state.api_version)),
        Err(error) if error.kind == Kind::Refused => Ok(Some(0)),
        Err(error) => Err(error),
    }
}

fn keymap<P: Port>(session: &mut Session<P>, command: &KeymapCommand, json: bool) -> Result<()> {
    match command {
        KeymapCommand::List { unlock } => {
            require_unlock(session, unlock)?;
            let keymap = keymap::read(session)?;
            if json {
                print_json(&keymap.layers.iter().map(keymap::layer_json).collect());
            } else {
                for layer in &keymap.layers {
                    println!("{}", keymap::layer_text(layer));
                }
            }
            note_unsaved_keymap(session)
        }
        KeymapCommand::Get {
            layer,
            positions,
            unlock,
        } => {
            require_unlock(session, unlock)?;
            let keymap = keymap::read(session)?;
            let layer = keymap::layer(&keymap, *layer)?;
            let keys = keymap::select(layer, positions)?;
            let catalog = behavior::Catalog::read(session)?;
            print_keys(layer, &keys, &catalog, json);
            note_unsaved_keymap(session)
        }
        KeymapCommand::Set {
            layer,
            settings,
            unlock,
            discard,
        } => {
            let assignments = keymap::parse(settings)?;
            unlock_and_release(session, unlock)?;
            let catalog = behavior::Catalog::read(session)?;
            let discard = discard.discard_unsaved;
            let layer = keymap::set(session, &catalog, *layer, &assignments, discard)?;
            let positions: Vec<_> = assignments.iter().map(|(position, _)| *position).collect();
            let keys = keymap::select(&layer, &positions)?;
            print_keys(&layer, &keys, &catalog, json);
            Ok(())
        }
        KeymapCommand::Rename {
            layer,
            name,
            unlock,
            discard,
        } => {
            keymap::check_name(name)?;
            require_unlock(session, unlock)?;
            let layer = keymap::rename(session, *layer, name, discard.discard_unsaved)?;
            if json {
                print_json(&keymap::layer_json(&layer));
            } else {
                println!("{}", keymap::layer_text(&layer));
            }
            Ok(())
        }
    }
}

fn print_keys(
    layer: &proto::zmk::keymap::Layer,
    keys: &[(u32, proto::zmk::keymap::BehaviorBinding)],
    catalog: &behavior::Catalog,
    json: bool,
) {
    if json {
        print_json(&keymap::to_json(layer, keys, catalog));
    } else {
        print!("{}", keymap::to_text(keys, catalog));
    }
}

fn note_unsaved_keymap<P: Port>(session: &mut Session<P>) -> Result<()> {
    if keymap::unsaved(session)? {
        eprintln!("注意: 保存していない変更を含みます。");
    }
    Ok(())
}

/// A key acts on its current binding when released, so changing the binding of a key that is
/// held to unlock the keyboard could leave its layer on. Gives the user time to let go.
fn unlock_and_release<P: Port>(session: &mut Session<P>, unlock: &Unlock) -> Result<()> {
    let locked = unlock.wait_unlock.is_some() && session.locked()?;
    require_unlock(session, unlock)?;
    if locked {
        eprintln!("ロックが解除されました。キーを離してください。");
        std::thread::sleep(RELEASE_TIME);
    }
    Ok(())
}

fn behavior<P: Port>(
    session: &mut Session<P>,
    command: &BehaviorCommand,
    json: bool,
) -> Result<()> {
    use behavior::{Catalog, Change};
    let assignments: Vec<_>;
    let (target, change, unlock, discard) = match command {
        BehaviorCommand::List { unlock } => {
            require_unlock(session, unlock)?;
            let catalog = Catalog::read(session)?;
            print_behaviors(&behavior::all(session, &catalog)?, &catalog, json);
            return Ok(());
        }
        BehaviorCommand::Get { target, unlock } => {
            require_unlock(session, unlock)?;
            let catalog = Catalog::read(session)?;
            let entry = behavior::get(session, &catalog, target)?;
            print_behavior(&entry, &catalog, json);
            if entry.unsaved() {
                eprintln!("注意: 保存していない変更を含みます。");
            }
            return Ok(());
        }
        BehaviorCommand::Set(args) => {
            assignments = stdin::parse(&args.settings)?;
            behavior::check(&args.target, &assignments, false)?;
            let change = Change::Set(&assignments);
            (&args.target, change, &args.unlock, &args.discard)
        }
        BehaviorCommand::Add(args) => {
            assignments = stdin::parse(&args.settings)?;
            behavior::check(&args.target, &assignments, true)?;
            let change = Change::Add(&assignments);
            (&args.target, change, &args.unlock, &args.discard)
        }
        BehaviorCommand::Reset {
            target,
            unlock,
            discard,
        } => (target, Change::Reset, unlock, discard),
    };
    require_unlock(session, unlock)?;
    let catalog = Catalog::read(session)?;
    let entry = behavior::change(session, &catalog, target, &change, discard.discard_unsaved)?;
    print_behavior(&entry, &catalog, json);
    Ok(())
}

fn combo<P: Port>(session: &mut Session<P>, command: &ComboCommand, json: bool) -> Result<()> {
    use combo::Change;
    let assignments: Vec<_>;
    let (slot, change, unlock, discard) = match command {
        ComboCommand::List { unlock } => {
            require_unlock(session, unlock)?;
            let catalog = behavior::Catalog::read(session)?;
            let combos = combo::all(session)?;
            if json {
                let list = combos.iter().map(|it| combo::to_json(it, &catalog));
                print_json(&list.collect());
            } else {
                print!("{}", combo::list_text(&combos, &catalog));
            }
            return Ok(());
        }
        ComboCommand::Get { slot, unlock } => {
            require_unlock(session, unlock)?;
            let catalog = behavior::Catalog::read(session)?;
            let state = combo::get(session, *slot)?;
            print_combo(&state, &catalog, json);
            return Ok(());
        }
        ComboCommand::Defaults(ComboDefaultsCommand::Get) => {
            let settings = combo::defaults(session)?;
            combo::require_api(&settings)?;
            print_combo_defaults(&settings, json);
            return Ok(());
        }
        ComboCommand::Defaults(ComboDefaultsCommand::Set {
            settings,
            unlock,
            discard,
        }) => {
            let assignments: Vec<_> = stdin::parse(settings)?;
            combo::check_defaults(&assignments)?;
            require_unlock(session, unlock)?;
            let settings = combo::set_defaults(session, &assignments, discard.discard_unsaved)?;
            print_combo_defaults(&settings, json);
            return Ok(());
        }
        ComboCommand::Add(args) => {
            assignments = stdin::parse(&args.settings)?;
            combo::check(&assignments, true)?;
            let change = Change::Add(&assignments);
            (args.slot, change, &args.unlock, &args.discard)
        }
        ComboCommand::Set(args) => {
            assignments = stdin::parse(&args.settings)?;
            combo::check(&assignments, false)?;
            let change = Change::Set(&assignments);
            (args.slot, change, &args.unlock, &args.discard)
        }
        ComboCommand::Delete {
            slot,
            unlock,
            discard,
        } => (*slot, Change::Delete, unlock, discard),
    };
    require_unlock(session, unlock)?;
    let catalog = behavior::Catalog::read(session)?;
    let state = combo::change(session, &catalog, slot, &change, discard.discard_unsaved)?;
    if matches!(change, Change::Delete) {
        if json {
            print_json(&combo::to_json(&state, &catalog));
        }
        return Ok(());
    }
    print_combo(&state, &catalog, json);
    Ok(())
}

fn macros<P: Port>(session: &mut Session<P>, command: &MacroCommand, json: bool) -> Result<()> {
    use macros::Change;
    let wanted;
    let (slot, change, unlock, discard) = match command {
        MacroCommand::List => {
            let list = macros::list(session)?;
            if json {
                print_json(&macros::list_json(&list));
            } else {
                print!("{}", macros::list_text(&list));
            }
            return Ok(());
        }
        MacroCommand::Get { slot, unlock } => {
            require_unlock(session, unlock)?;
            let catalog = behavior::Catalog::read(session)?;
            print_macro(&macros::get(session, *slot)?, &catalog, json);
            return Ok(());
        }
        MacroCommand::Defaults(MacroDefaultsCommand::Get) => {
            let settings = macros::defaults(session)?;
            macros::require_api(&settings)?;
            print_macro_defaults(&settings, json);
            return Ok(());
        }
        MacroCommand::Defaults(MacroDefaultsCommand::Set {
            settings,
            unlock,
            discard,
        }) => {
            let tap_ms = macros::parse_defaults(&stdin::parse::<behavior::Assignment>(settings)?)?;
            require_unlock(session, unlock)?;
            let settings = macros::set_defaults(session, tap_ms, discard.discard_unsaved)?;
            print_macro_defaults(&settings, json);
            return Ok(());
        }
        MacroCommand::Add(args) => {
            wanted = macros::parse(&args.settings, true)?;
            (args.slot, Change::Add(&wanted), &args.unlock, &args.discard)
        }
        MacroCommand::Set(args) => {
            wanted = macros::parse(&args.settings, false)?;
            (args.slot, Change::Set(&wanted), &args.unlock, &args.discard)
        }
        MacroCommand::Delete {
            slot,
            unlock,
            discard,
        } => (*slot, Change::Delete, unlock, discard),
    };
    require_unlock(session, unlock)?;
    let catalog = behavior::Catalog::read(session)?;
    let state = macros::change(session, &catalog, slot, &change, discard.discard_unsaved)?;
    if matches!(change, Change::Delete) {
        if json {
            print_json(&macros::to_json(&state, &catalog));
        }
        return Ok(());
    }
    print_macro(&state, &catalog, json);
    Ok(())
}

fn bluetooth<P: Port>(
    session: &mut Session<P>,
    command: &BluetoothCommand,
    json: bool,
) -> Result<()> {
    // Mistakes are reported before asking the user to unlock.
    let changed = match command {
        BluetoothCommand::List => {
            let profiles = bluetooth::profiles(session)?;
            if json {
                print_json(&profiles.iter().map(bluetooth::to_json).collect());
            } else {
                for profile in &profiles {
                    println!("{}", bluetooth::to_text(profile));
                }
            }
            return Ok(());
        }
        BluetoothCommand::Select { profile, unlock } => {
            bluetooth::profile(session, *profile)?;
            require_unlock(session, unlock)?;
            bluetooth::select(session, *profile)?
        }
        BluetoothCommand::Rename {
            profile,
            name,
            unlock,
        } => {
            bluetooth::check_name(name)?;
            bluetooth::paired_profile(session, *profile)?;
            require_unlock(session, unlock)?;
            bluetooth::rename(session, *profile, name)?
        }
        BluetoothCommand::Unpair {
            profile,
            yes,
            unlock,
        } => {
            let target = bluetooth::paired_profile(session, *profile)?;
            if !yes {
                return Err(Error::usage(format!(
                    "次のペアリングを解除するには --yes を付けてください。何も変更していません。\n{}",
                    bluetooth::to_text(&target)
                )));
            }
            require_unlock(session, unlock)?;
            bluetooth::unpair(session, *profile, &target.address)?;
            eprintln!("解除しました: {}", bluetooth::to_text(&target).trim_start());
            return Ok(());
        }
        BluetoothCommand::Output { output, unlock } => {
            let output = match output {
                None => bluetooth::output(session)?,
                Some(output) => {
                    require_unlock(session, unlock)?;
                    bluetooth::set_output(session, *output)?;
                    if *output == bluetooth::Output::Ble {
                        eprintln!(
                            "USB で通信できなくなった場合は、USB を挿し直してください。ドングルは usb に戻ります。"
                        );
                    }
                    *output
                }
            };
            if json {
                print_json(&serde_json::json!({ "output": output.name() }));
            } else {
                println!("{}", output.name());
            }
            return Ok(());
        }
    };
    if json {
        print_json(&bluetooth::to_json(&changed));
    } else {
        println!("{}", bluetooth::to_text(&changed));
    }
    Ok(())
}

fn reset<P: Port>(session: &mut Session<P>, yes: bool, unlock: &Unlock) -> Result<()> {
    if !yes {
        return Err(Error::usage(
            "キーマップ、キー動作、コンボ、マクロ、トラックボール、センサー、ディスプレイ、タッチパッドの設定をすべて初期値に戻します。元に戻せません。実行するには --yes を付けてください。何も変更していません。",
        ));
    }
    reset::check(session)?;
    unlock_and_release(session, unlock)?;
    eprintln!("初期化しています。1分ほどかかることがあります。USB を抜かないでください。");
    reset::reset(session)?;
    eprintln!("すべての設定を初期化しました。");
    Ok(())
}

fn print_macro(state: &proto::runtime_macro::MacroDetail, catalog: &behavior::Catalog, json: bool) {
    if json {
        print_json(&macros::to_json(state, catalog));
    } else {
        print!("{}", macros::to_text(state, catalog));
    }
    if state.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
}

fn print_macro_defaults(settings: &proto::runtime_macro::MacroGlobalSettings, json: bool) {
    if json {
        print_json(&serde_json::json!({ "tap_ms": settings.tap_ms }));
    } else {
        print!("{}", macros::defaults_text(settings));
    }
    if settings.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
}

fn print_combo(state: &proto::runtime_combo::Combo, catalog: &behavior::Catalog, json: bool) {
    if json {
        print_json(&combo::to_json(state, catalog));
    } else {
        print!("{}", combo::to_text(state, catalog));
    }
    if state.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
    if let Some(problem) = combo::problem(state) {
        eprintln!("注意: {problem}");
    }
}

fn print_combo_defaults(settings: &proto::runtime_combo::GlobalSettings, json: bool) {
    if json {
        print_json(&combo::defaults_json(settings));
    } else {
        print!("{}", combo::defaults_text(settings));
    }
    if settings.unsaved {
        eprintln!("注意: 保存していない変更を含みます。");
    }
}

fn print_behavior(entry: &behavior::Entry, catalog: &behavior::Catalog, json: bool) {
    if json {
        print_json(&entry.to_json(catalog));
    } else {
        print!("{}", entry.to_text(catalog));
    }
}

fn print_behaviors(entries: &[behavior::Entry], catalog: &behavior::Catalog, json: bool) {
    if json {
        print_json(&entries.iter().map(|entry| entry.to_json(catalog)).collect());
        return;
    }
    let width = entries
        .iter()
        .map(|entry| entry.target().to_string().chars().count());
    let width = width.max().unwrap_or(0);
    for entry in entries {
        let state = match (entry.unsaved(), entry.customized()) {
            (true, _) => "未保存  ",
            (false, true) => "変更済み",
            (false, false) => "初期設定",
        };
        let line = format!(
            "{:width$}  {state}  {}",
            entry.target().to_string(),
            entry.name()
        );
        println!("{}", line.trim_end());
    }
}

fn require_unlock<P: Port>(session: &mut Session<P>, unlock: &Unlock) -> Result<()> {
    wait_unlock(session, unlock)?;
    if session.locked()? {
        return Err(Error::locked());
    }
    Ok(())
}

fn wait_unlock<P: Port>(session: &mut Session<P>, unlock: &Unlock) -> Result<()> {
    let Some(seconds) = unlock.wait_unlock else {
        return Ok(());
    };
    let limit = Duration::from_secs(seconds);
    let start = Instant::now();
    let mut prompted = false;
    while session.locked()? {
        if start.elapsed() >= limit {
            return Err(Error::locked());
        }
        if !prompted {
            eprintln!(
                "Studio のロックを解除してください（Tab、Backspace の順に押したまま C または ,）。"
            );
            prompted = true;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(())
}

fn print_settings(info: &proto::trackball::Info, keys: &[Key], json: bool) {
    if json {
        print_json(&settings_json(info, keys));
        return;
    }
    for key in keys {
        if let Some(value) = trackball::value(info, *key) {
            println!("{}={value}", key.name());
        }
    }
}

fn settings_json(info: &proto::trackball::Info, keys: &[Key]) -> serde_json::Value {
    keys.iter()
        .filter_map(|key| {
            Some((
                key.name().to_owned(),
                trackball::value(info, *key)?.to_json(),
            ))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn print_json(value: &serde_json::Value) {
    println!("{value:#}");
}
