mod behavior;
mod error;
mod keys;
mod proto;
mod sensor;
mod session;
#[cfg(test)]
mod tests;
mod trackball;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use serialport::{SerialPort, SerialPortType};

use error::{Error, Result};
use session::{Port, Session};
use trackball::{Assignment, Key};

const PRODUCT: &str = "rokibo";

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
  rokibo behavior list
  rokibo behavior add tap-dance:0 name=Esc/Caps bindings=key:ESC,key:CAPS"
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
    /// キー動作（Hold-Tap、Tap Dance、Mod-Morph）を参照・変更します。ロックの解除が必要です
    #[command(subcommand)]
    Behavior(BehaviorCommand),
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
        #[arg(value_name = "KEY=VALUE", required = true)]
        assignments: Vec<sensor::Assignment>,
        #[command(flatten)]
        unlock: Unlock,
        /// 保存していない変更が残っていたら、破棄してから変更します。
        /// ほかのアプリで変えた、センサーの全設定が対象です
        #[arg(long)]
        discard_unsaved: bool,
    },
}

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
時間の単位はミリ秒です。移るまでの時間は、初期の確認の間隔から計算した範囲にも収める必要があります。";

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
  \"Momentary Layer:1\"        動作名と引数。引数は : で区切ります";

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
    #[arg(value_name = "KEY=VALUE", required = true)]
    assignments: Vec<behavior::Assignment>,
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
  trackball.scroll_layers  ボールでスクロールするレイヤーの番号。5,6 または none")]
struct SetArgs {
    #[arg(value_name = "KEY=VALUE", required = true)]
    assignments: Vec<Assignment>,
    #[command(flatten)]
    unlock: Unlock,
    /// 保存していない変更が機器に残っていたら、破棄してから変更します。
    /// ほかのアプリで変えた回転や慣性など、ボールの全設定が対象です
    #[arg(long)]
    discard_unsaved: bool,
}

fn main() -> ExitCode {
    match run(&Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("エラー: {error}");
            ExitCode::from(error.kind.exit_code())
        }
    }
}

fn run(cli: &Cli) -> Result<()> {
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
        Command::Behavior(command) => behavior(&mut session, command, cli.json),
    }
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
    if json {
        print_json(&serde_json::json!({
            "port": path,
            "name": name,
            "locked": locked,
            "trackball_api_version": api,
            "behaviors_api_version": behaviors_api,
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
    // Report mistakes before asking the user to unlock.
    trackball::check(&trackball::get(session)?, &args.assignments)?;
    wait_unlock(session, &args.unlock)?;
    let mut info = trackball::get(session)?;
    if info.unsaved && args.discard_unsaved {
        info = trackball::discard(session)?;
        eprintln!("保存していない変更を破棄しました。");
    }
    let info = trackball::set(session, &info, &args.assignments)?;
    let keys: Vec<_> = args.assignments.iter().map(Assignment::key).collect();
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
            assignments,
            unlock,
            discard_unsaved,
        } => {
            sensor::check(assignments)?;
            require_unlock(session, unlock)?;
            let sensor = sensor::Sensor::find(session)?;
            let state = sensor.set(session, assignments, *discard_unsaved)?;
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

fn behavior<P: Port>(
    session: &mut Session<P>,
    command: &BehaviorCommand,
    json: bool,
) -> Result<()> {
    use behavior::{Catalog, Change};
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
            behavior::check(&args.target, &args.assignments, false)?;
            let change = Change::Set(&args.assignments);
            (&args.target, change, &args.unlock, &args.discard)
        }
        BehaviorCommand::Add(args) => {
            behavior::check(&args.target, &args.assignments, true)?;
            let change = Change::Add(&args.assignments);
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
    let width = entries.iter().map(|entry| entry.target().chars().count());
    let width = width.max().unwrap_or(0);
    for entry in entries {
        let state = match (entry.unsaved(), entry.customized()) {
            (true, _) => "未保存  ",
            (false, true) => "変更済み",
            (false, false) => "初期設定",
        };
        let line = format!("{:width$}  {state}  {}", entry.target(), entry.name());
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
