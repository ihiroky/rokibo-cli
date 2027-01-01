mod error;
mod proto;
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
  rokibo set trackball.sensitivity=1.5 trackball.scroll_layers=6"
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
    /// ロックの解除を待ちます。秒数を省略すると60秒待ちます
    #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "60", require_equals = true)]
    wait_unlock: Option<u64>,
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
    if json {
        print_json(&serde_json::json!({
            "port": path,
            "name": name,
            "locked": locked,
            "trackball_api_version": api,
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
    println!(
        "トラックボール: {}",
        match api {
            None => "非対応".to_owned(),
            Some(0) => "参照のみ（ファームウェアの更新が必要）".to_owned(),
            Some(version) => format!("参照と変更（API {version}）"),
        }
    );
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
    if let Some(seconds) = args.wait_unlock {
        wait_unlock(session, Duration::from_secs(seconds))?;
    }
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

fn wait_unlock<P: Port>(session: &mut Session<P>, limit: Duration) -> Result<()> {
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
